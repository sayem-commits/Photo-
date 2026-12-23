use photolite::{decode_path_with_preview, Frame};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

pub const WM_DECODE_WAKE: u32 = WM_APP + 0x31;
const WORK_QUEUE_CAPACITY: usize = 4;
const RESULT_QUEUE_CAPACITY: usize = 2;

struct Job {
    id: u64,
    path: PathBuf,
    foreground: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

struct ActiveJob {
    path: PathBuf,
    foreground: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    active: Option<ActiveJob>,
    shutting_down: bool,
}

struct JobQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

pub enum WorkerEvent {
    Preview {
        id: u64,
        path: PathBuf,
        frame: Frame,
    },
    Ready {
        id: u64,
        path: PathBuf,
        frame: Frame,
    },
    Failed {
        id: u64,
        path: PathBuf,
        message: String,
    },
}

pub struct DecodeWorkers {
    queue: Arc<JobQueue>,
    results: Option<Receiver<WorkerEvent>>,
    window: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl DecodeWorkers {
    pub fn new() -> Result<Self, String> {
        let queue = Arc::new(JobQueue {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        });
        let (result_tx, result_rx) = mpsc::sync_channel::<WorkerEvent>(RESULT_QUEUE_CAPACITY);
        let window = Arc::new(AtomicIsize::new(0));
        let thread_queue = Arc::clone(&queue);
        let thread_window = Arc::clone(&window);
        let thread = thread::Builder::new()
            .name("photolite-decode".to_owned())
            .spawn(move || {
                while let Some(job) = next_job(&thread_queue) {
                    let decoded = decode_path_with_preview(&job.path, |frame| {
                        if job.foreground.load(Ordering::Acquire)
                            && !job.cancelled.load(Ordering::Acquire)
                        {
                            let _ = deliver(
                                &result_tx,
                                &thread_window,
                                WorkerEvent::Preview {
                                    id: job.id,
                                    path: job.path.clone(),
                                    frame,
                                },
                            );
                        }
                    });

                    if !job.cancelled.load(Ordering::Acquire) {
                        match decoded {
                            Ok(frame) => {
                                let _ = deliver(
                                    &result_tx,
                                    &thread_window,
                                    WorkerEvent::Ready {
                                        id: job.id,
                                        path: job.path.clone(),
                                        frame,
                                    },
                                );
                            }
                            Err(message) => {
                                let _ = deliver(
                                    &result_tx,
                                    &thread_window,
                                    WorkerEvent::Failed {
                                        id: job.id,
                                        path: job.path.clone(),
                                        message,
                                    },
                                );
                            }
                        }
                    }
                    clear_active(&thread_queue, &job.path);
                }
            })
            .map_err(|error| format!("Could not start image worker: {error}"))?;

        Ok(Self {
            queue,
            results: Some(result_rx),
            window,
            thread: Some(thread),
        })
    }

    pub fn set_window(&self, hwnd: HWND) {
        self.window.store(hwnd as isize, Ordering::Release);
    }

    /// Queue a decode, promoting an existing job when it becomes the visible photo.
    /// When the bounded queue is full, a foreground request replaces its least
    /// useful queued job and returns that path so the UI can clear its pending flag.
    pub fn request(
        &self,
        id: u64,
        path: PathBuf,
        foreground: bool,
    ) -> Result<Option<PathBuf>, ()> {
        let mut state = lock_state(&self.queue);
        if state.shutting_down {
            return Err(());
        }

        if let Some(index) = state.jobs.iter().position(|job| job.path == path) {
            if foreground {
                let job = state.jobs.remove(index).expect("queued job index is valid");
                job.foreground.store(true, Ordering::Release);
                job.cancelled.store(false, Ordering::Release);
                state.jobs.push_front(job);
                drop(state);
                self.queue.ready.notify_one();
            }
            return Ok(None);
        }

        if let Some(active) = state.active.as_ref().filter(|job| job.path == path) {
            active.cancelled.store(false, Ordering::Release);
            if foreground {
                active.foreground.store(true, Ordering::Release);
            }
            return Ok(None);
        }

        let evicted = if state.jobs.len() >= WORK_QUEUE_CAPACITY {
            if !foreground {
                return Err(());
            }
            let index = state
                .jobs
                .iter()
                .rposition(|job| !job.foreground.load(Ordering::Acquire))
                .unwrap_or(state.jobs.len() - 1);
            state.jobs.remove(index).map(|job| job.path)
        } else {
            None
        };

        let job = Job {
            id,
            path,
            foreground: Arc::new(AtomicBool::new(foreground)),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        if foreground {
            state.jobs.push_front(job);
        } else {
            state.jobs.push_back(job);
        }
        drop(state);
        self.queue.ready.notify_one();
        Ok(evicted)
    }

    /// Promote queued or active work when a prefetched path becomes visible.
    /// If it has already produced a result, the UI will consume that result
    /// instead of starting a duplicate decode.
    pub fn promote(&self, path: &Path) {
        let mut state = lock_state(&self.queue);
        if let Some(index) = state.jobs.iter().position(|job| job.path == path) {
            let job = state.jobs.remove(index).expect("queued job index is valid");
            job.foreground.store(true, Ordering::Release);
            job.cancelled.store(false, Ordering::Release);
            state.jobs.push_front(job);
            drop(state);
            self.queue.ready.notify_one();
        } else if let Some(active) = state
            .active
            .as_ref()
            .filter(|job| job.path.as_path() == path)
        {
            active.cancelled.store(false, Ordering::Release);
            active.foreground.store(true, Ordering::Release);
        }
    }

    /// Discard queued work that no longer helps the current selection and mark
    /// a stale in-flight decode so it won't send a large result back to the UI.
    pub fn cancel_obsolete(&self, keep_path: &Path) -> Vec<PathBuf> {
        let mut state = lock_state(&self.queue);
        let mut cancelled = Vec::new();
        state.jobs.retain(|job| {
            if job.path.as_path() == keep_path {
                true
            } else {
                cancelled.push(job.path.clone());
                false
            }
        });
        if let Some(active) = state
            .active
            .as_ref()
            .filter(|job| job.path.as_path() != keep_path)
        {
            active.foreground.store(false, Ordering::Release);
            if !active.cancelled.swap(true, Ordering::AcqRel) {
                cancelled.push(active.path.clone());
            }
        }
        cancelled
    }

    pub fn drain(&self) -> Vec<WorkerEvent> {
        let Some(receiver) = &self.results else {
            return Vec::new();
        };
        let mut events = Vec::new();
        loop {
            match receiver.try_recv() {
                Ok(event) => events.push(event),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        events
    }
}

impl Drop for DecodeWorkers {
    fn drop(&mut self) {
        self.window.store(0, Ordering::Release);
        // Dropping the receiver unblocks a worker waiting to deliver a result.
        self.results.take();
        {
            let mut state = lock_state(&self.queue);
            state.shutting_down = true;
            state.jobs.clear();
            if let Some(active) = state.active.as_ref() {
                active.foreground.store(false, Ordering::Release);
                active.cancelled.store(true, Ordering::Release);
            }
        }
        self.queue.ready.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn next_job(queue: &JobQueue) -> Option<Job> {
    let mut state = lock_state(queue);
    loop {
        if state.shutting_down {
            return None;
        }
        if !state.jobs.is_empty() {
            let index = state
                .jobs
                .iter()
                .position(|job| job.foreground.load(Ordering::Acquire))
                .unwrap_or(0);
            let job = state.jobs.remove(index).expect("queued job index is valid");
            state.active = Some(ActiveJob {
                path: job.path.clone(),
                foreground: Arc::clone(&job.foreground),
                cancelled: Arc::clone(&job.cancelled),
            });
            return Some(job);
        }
        state = queue
            .ready
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

fn clear_active(queue: &JobQueue, path: &Path) {
    let mut state = lock_state(queue);
    if state
        .active
        .as_ref()
        .is_some_and(|job| job.path.as_path() == path)
    {
        state.active = None;
    }
}

fn lock_state(queue: &JobQueue) -> MutexGuard<'_, QueueState> {
    queue
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn deliver(sender: &SyncSender<WorkerEvent>, window: &AtomicIsize, event: WorkerEvent) -> bool {
    if sender.send(event).is_err() {
        return false;
    }
    let hwnd = window.load(Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, WM_DECODE_WAKE, 0, 0);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued_job(id: u64, path: &str, foreground: bool) -> Job {
        Job {
            id,
            path: PathBuf::from(path),
            foreground: Arc::new(AtomicBool::new(foreground)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn foreground_photo_is_dequeued_before_prefetch() {
        let queue = JobQueue {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        {
            let mut state = lock_state(&queue);
            state.jobs.push_back(queued_job(1, "prefetch.jpg", false));
            state.jobs.push_back(queued_job(2, "selected.jpg", true));
        }

        let job = next_job(&queue).expect("queued job should be available");
        assert_eq!(job.path, PathBuf::from("selected.jpg"));
    }
}
