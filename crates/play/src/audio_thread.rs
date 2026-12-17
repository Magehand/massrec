//! One long-lived thread for everything that opens or closes the output device.
//!
//! cpal initialises COM on whichever thread first touches an ASIO (or WASAPI)
//! device and uninitialises it when that thread exits. Opening the output on a
//! pooled worker (tokio's blocking pool reaps idle threads after ~10 s) tore the
//! driver down under the running stream, and the process died without a word.
//! Opening, closing and dropping the output here keeps the driver on one thread
//! that lives as long as the program, as the recorder's engine thread does.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;

use parking_lot::Mutex;

type Job = Box<dyn FnOnce() + Send>;

pub struct AudioThread {
    tx: Mutex<mpsc::Sender<Job>>,
}

impl AudioThread {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("masscap-audio".into())
            .spawn(move || {
                for job in rx {
                    // A panicking job must not take the thread (and the driver) with it.
                    let _ = catch_unwind(AssertUnwindSafe(job));
                }
            })
            .expect("spawn audio thread");
        Self { tx: Mutex::new(tx) }
    }

    /// Run `f` on the audio thread and wait for its result.
    pub fn call<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Result<R, String> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        self.tx
            .lock()
            .send(Box::new(move || {
                let _ = rtx.send(f());
            }))
            .map_err(|_| "audio thread stopped".to_string())?;
        rrx.recv().map_err(|_| "audio thread job failed".to_string())
    }
}
