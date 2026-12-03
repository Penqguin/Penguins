use crate::live::LiveConnection;
use crate::t3::Result;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

pub type Printer = Arc<dyn Fn(String) -> io::Result<()> + Send + Sync>;

pub struct Watch {
    jobs: mpsc::Sender<Job>,
    stopped: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
}

struct Job {
    run_id: String,
    status: String,
}

#[derive(Default)]
struct Progress {
    status: String,
    outstanding: usize,
}

impl Watch {
    pub fn start(thread_id: String, connection: LiveConnection, printer: Printer) -> Result<Self> {
        let (jobs, incoming) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Progress::default()));
        let worker_stopped = stopped.clone();
        let worker_progress = progress.clone();
        std::thread::Builder::new()
            .name("penguins-live".to_owned())
            .spawn(move || {
                follow_jobs(
                    thread_id,
                    connection,
                    printer,
                    incoming,
                    &worker_stopped,
                    &worker_progress,
                );
            })?;
        Ok(Self {
            jobs,
            stopped,
            progress,
        })
    }

    pub fn follow(&self, run_id: String, status: String) -> Result<()> {
        let mut progress = self.progress.lock().unwrap();
        if progress.outstanding == 0 {
            progress.status.clone_from(&status);
        }
        self.jobs
            .send(Job { run_id, status })
            .map_err(|_| "Live replies stopped. Use /refresh to check the thread.")?;
        progress.outstanding += 1;
        Ok(())
    }

    pub fn status(&self) -> String {
        self.progress.lock().unwrap().status.clone()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

fn follow_jobs(
    thread_id: String,
    mut connection: LiveConnection,
    printer: Printer,
    incoming: mpsc::Receiver<Job>,
    stopped: &AtomicBool,
    progress: &Mutex<Progress>,
) {
    let print = |message| {
        if stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        printer(message)
    };
    for job in incoming {
        if stopped.load(Ordering::Relaxed) {
            break;
        }
        let mut last_status = job.status;
        progress.lock().unwrap().status.clone_from(&last_status);
        let mut output = Lines::default();
        let result = connection.follow(
            &thread_id,
            &job.run_id,
            stopped,
            |status| {
                if status == last_status {
                    return Ok(false);
                }
                progress.lock().unwrap().status = status.to_owned();
                if status == "waiting" {
                    print("This thread needs input in T3 Code.\n".into())?;
                }
                last_status = status.to_owned();
                Ok(false)
            },
            |text, boundary| output.write(text, boundary, print),
        );
        {
            let mut progress = progress.lock().unwrap();
            progress.outstanding -= 1;
            if result.is_err() {
                progress.status = "unknown".to_owned();
            }
        }
        let notice = match result {
            Err(error) => format!(
                "Live replies stopped for this turn. Use /refresh to check the thread. {}\n",
                crate::terminal_text(&error.to_string())
            ),
            Ok(Some(status)) => format!("Turn {}.\n", crate::one_line(&status)),
            Ok(None) => break,
        };
        if print(notice).is_err() {
            break;
        }
    }
}

#[derive(Default)]
struct Lines {
    pending: String,
}

impl Lines {
    fn write(
        &mut self,
        text: &str,
        boundary: bool,
        print: impl FnOnce(String) -> io::Result<()>,
    ) -> io::Result<()> {
        self.pending.push_str(text);
        // Rustyline redraws the draft on a new row after each print.
        let ready = if boundary {
            self.pending.len()
        } else {
            self.pending.rfind('\n').map_or(0, |index| index + 1)
        };
        if ready == 0 {
            return Ok(());
        }
        let mut text: String = self.pending.drain(..ready).collect();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        print(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraws_only_at_complete_lines_or_message_boundaries() {
        let mut lines = Lines::default();
        let mut printed = Vec::new();
        let mut print = |text| {
            printed.push(text);
            Ok(())
        };
        lines.write("First line\nSec", false, &mut print).unwrap();
        lines.write("ond line", false, &mut print).unwrap();
        lines.write("", true, &mut print).unwrap();
        assert_eq!(printed, ["First line\n", "Second line\n"]);
    }
}
