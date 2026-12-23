use photolite::{decode_path_with_preview, Frame};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicIsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

pub const WM_DECODE_WAKE: u32 = WM_APP + 0x31;
const WORKER_COUNT: usize = 2;
const WORK_QUEUE_CAPACITY: usize = 8;
const RESULT_QUEUE_CAPACITY: usize = 4;

enum Job {
    Decode {
        id: u64,
        path: PathBuf,
        foreground: bool,
    },
    Stop,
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
    jobs: SyncSender<Job>,
    results: Option<Receiver<WorkerEvent>>,
    window: Arc<AtomicIsize>,
    threads: Vec<JoinHandle<()>>,
}

impl DecodeWorkers {
    pub fn new() -> Result<Self, String> {
        let (job_tx, job_rx) = mpsc::sync_channel::<Job>(WORK_QUEUE_CAPACITY);
        let (result_tx, result_rx) = mpsc::sync_channel::<WorkerEvent>(RESULT_QUEUE_CAPACITY);
        let shared_receiver = Arc::new(Mutex::new(job_rx));
        let decode_gate = Arc::new(Mutex::new(()));
        let window = Arc::new(AtomicIsize::new(0));
        let mut threads = Vec::with_capacity(WORKER_COUNT);

        for index in 0..WORKER_COUNT {
            let receiver = Arc::clone(&shared_receiver);
            let sender = result_tx.clone();
            let gate = Arc::clone(&decode_gate);
            let hwnd = Arc::clone(&window);
            let thread = thread::Builder::new()
                .name(format!("photolite-decode-{index}"))
                .spawn(move || loop {
                    let next = match receiver.lock() {
                        Ok(guard) => guard.recv(),
                        Err(poisoned) => poisoned.into_inner().recv(),
                    };
                    let job = match next {
                        Ok(Job::Decode { id, path, foreground }) => (id, path, foreground),
                        Ok(Job::Stop) | Err(_) => break,
                    };
                    let (id, path, foreground) = job;

                    let decoded = {
                        let _decode_guard = match gate.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        decode_path_with_preview(&path, |frame| {
                            if foreground {
                                let _ = deliver(
                                    &sender,
                                    &hwnd,
                                    WorkerEvent::Preview {
                                        id,
                                        path: path.clone(),
                                        frame,
                                    },
                                );
                            }
                        })
                    };

                    match decoded {
                        Ok(frame) => {
                            let _ = deliver(
                                &sender,
                                &hwnd,
                                WorkerEvent::Ready {
                                    id,
                                    path,
                                    frame,
                                },
                            );
                        }
                        Err(message) => {
                            let _ = deliver(
                                &sender,
                                &hwnd,
                                WorkerEvent::Failed { id, path, message },
                            );
                        }
                    }
                })
                .map_err(|error| error.to_string());

            match thread {
                Ok(handle) => threads.push(handle),
                Err(error) => {
                    drop(result_rx);
                    for _ in 0..threads.len() {
                        let _ = job_tx.send(Job::Stop);
                    }
                    for handle in threads {
                        let _ = handle.join();
                    }
                    return Err(format!("Could not start image worker: {error}"));
                }
            }
        }

        drop(result_tx);
        Ok(Self {
            jobs: job_tx,
            results: Some(result_rx),
            window,
            threads,
        })
    }

    pub fn set_window(&self, hwnd: HWND) {
        self.window.store(hwnd as isize, Ordering::Release);
    }

    pub fn request(&self, id: u64, path: PathBuf, foreground: bool) -> Result<(), ()> {
        self.jobs
            .try_send(Job::Decode { id, path, foreground })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => (),
            })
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
        // Unblock any worker waiting to send a completed frame before joining.
        self.results.take();
        for _ in 0..self.threads.len() {
            let _ = self.jobs.send(Job::Stop);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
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
