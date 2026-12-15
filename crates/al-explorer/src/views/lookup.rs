//! Daemon questions asked off the input loop.
//!
//! Each view that looks something up owns a [`Lookup`]: one thread with its own
//! daemon connection. The view asks, keeps drawing, and picks the answer up in
//! [`Lookup::poll`] on a later tick. A question replaces the one before it, so
//! the thread skips questions that were overtaken while it waited, and an
//! answer that comes in late is dropped. Quitting does not wait for the thread.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use al_protocol::DaemonClient;
use serde_json::Value;

use crate::cli::commands::request_checked;

/// A daemon method with its parameters.
pub(crate) type Request = (&'static str, Option<Value>);
type Answer = Result<Vec<Value>, String>;
type Ask = Box<dyn FnMut(Request) -> Result<Value, String> + Send>;

struct Worker {
    questions: Sender<(u64, Vec<Request>)>,
    answers: Receiver<(u64, Answer)>,
}

pub(crate) struct Lookup {
    /// How the thread asks. The thread takes it with the first question.
    ask: Option<Ask>,
    worker: Option<Worker>,
    /// The number of the last question, or of the last cancellation.
    newest: u64,
    waiting: bool,
}

impl Lookup {
    /// Asks the daemon of `project_root`, and connects to it again after an
    /// error because the connection may be gone.
    pub(crate) fn new(project_root: PathBuf) -> Self {
        let mut client: Option<DaemonClient> = None;
        Self::asking(move |(method, params)| {
            if client.is_none() {
                client = Some(
                    DaemonClient::connect(&project_root)
                        .map_err(|error| format!("Cannot connect to daemon: {error}"))?,
                );
            }
            let connected = client.as_mut().ok_or("Cannot connect to daemon")?;
            request_checked(connected, method, params).map_err(|error| {
                client = None;
                format!("Daemon error ({method}): {error}")
            })
        })
    }

    pub(crate) fn asking(
        ask: impl FnMut(Request) -> Result<Value, String> + Send + 'static,
    ) -> Self {
        Self {
            ask: Some(Box::new(ask)),
            worker: None,
            newest: 0,
            waiting: false,
        }
    }

    /// Ask `requests` in order. Their answer holds one result for each, or the
    /// first error.
    pub(crate) fn ask(&mut self, requests: Vec<Request>) {
        self.newest += 1;
        self.waiting = true;
        if let Some(ask) = self.ask.take() {
            self.worker = Some(start_worker(ask));
        }
        if let Some(worker) = &self.worker {
            // A thread that is gone shows up in `poll` as a closed channel.
            let _ = worker.questions.send((self.newest, requests));
        }
    }

    /// Give up on the question, if there is one.
    pub(crate) fn cancel(&mut self) {
        if std::mem::take(&mut self.waiting) {
            self.newest += 1;
            if let Some(worker) = &self.worker {
                let _ = worker.questions.send((self.newest, Vec::new()));
            }
        }
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// The answer to the newest question, once.
    pub(crate) fn poll(&mut self) -> Option<Answer> {
        if !self.waiting {
            return None;
        }
        let worker = self.worker.as_ref()?;
        loop {
            match worker.answers.try_recv() {
                Ok((number, answer)) if number == self.newest => {
                    self.waiting = false;
                    return Some(answer);
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.waiting = false;
                    return Some(Err("The lookup thread stopped without an answer".into()));
                }
            }
        }
    }
}

fn start_worker(mut ask: Ask) -> Worker {
    let (questions, asked) = mpsc::channel::<(u64, Vec<Request>)>();
    let (answer, answers) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(mut question) = asked.recv() {
            while let Ok(newer) = asked.try_recv() {
                question = newer;
            }
            let (number, requests) = question;
            if requests.is_empty() {
                continue;
            }
            let results = requests.into_iter().map(&mut ask).collect();
            if answer.send((number, results)).is_err() {
                return;
            }
        }
    });
    Worker { questions, answers }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A daemon that answers when the test lets it, and the requests it saw.
    pub(crate) struct SlowDaemon {
        pub(crate) seen: Arc<Mutex<Vec<Value>>>,
        release: Sender<()>,
    }

    impl SlowDaemon {
        pub(crate) fn new(
            answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + 'static,
        ) -> (Self, Lookup) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (release, released) = mpsc::channel();
            let log = Arc::clone(&seen);
            let lookup = Lookup::asking(move |(method, params)| {
                let params = params.unwrap_or(Value::Null);
                log.lock().unwrap().push(params.clone());
                released.recv().map_err(|_| "the test is over")?;
                answer(method, &params)
            });
            (Self { seen, release }, lookup)
        }

        /// Wait until it works on its request number `count`.
        pub(crate) fn wait_for(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.seen.lock().unwrap().len() < count {
                assert!(Instant::now() < deadline, "request {count} did not arrive");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        pub(crate) fn answer_one(&self) {
            self.release.send(()).unwrap();
        }
    }

    /// Run `poll` until it is true.
    pub(crate) fn until(mut poll: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !poll() {
            assert!(Instant::now() < deadline, "no answer");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn echo(method: &str, params: &Value) -> Result<Value, String> {
        Ok(serde_json::json!([method, params]))
    }

    #[test]
    fn only_the_newest_question_is_answered() {
        let (daemon, mut lookup) = SlowDaemon::new(echo);
        lookup.ask(vec![("events", Some("a".into()))]);
        daemon.wait_for(1);
        for text in ["ab", "abc", "abcd"] {
            lookup.ask(vec![("events", Some(text.into()))]);
        }
        daemon.answer_one();
        daemon.wait_for(2);
        assert!(lookup.poll().is_none(), "the late answer is dropped");
        daemon.answer_one();
        let mut answer = None;
        until(|| {
            answer = lookup.poll();
            answer.is_some()
        });
        assert_eq!(
            answer.unwrap().unwrap(),
            [serde_json::json!(["events", "abcd"])]
        );
        assert_eq!(*daemon.seen.lock().unwrap(), ["a", "abcd"]);
        assert!(!lookup.is_waiting() && lookup.poll().is_none());
    }

    #[test]
    fn a_cancelled_question_has_no_answer() {
        let (daemon, mut lookup) = SlowDaemon::new(echo);
        lookup.ask(vec![("events", None)]);
        daemon.wait_for(1);
        lookup.cancel();
        assert!(!lookup.is_waiting());
        daemon.answer_one();
        lookup.ask(vec![("trace", Some("next".into()))]);
        daemon.wait_for(2);
        assert!(lookup.poll().is_none());
        daemon.answer_one();
        until(|| match lookup.poll() {
            Some(answer) => {
                assert_eq!(answer.unwrap(), [serde_json::json!(["trace", "next"])]);
                true
            }
            None => false,
        });
    }

    #[test]
    fn the_first_error_ends_a_question_and_a_lost_thread_is_reported() {
        let mut lookup = Lookup::asking(|(method, _)| Err(format!("no {method}")));
        lookup.ask(vec![("one", None), ("two", None)]);
        until(|| match lookup.poll() {
            Some(answer) => answer == Err("no one".to_string()),
            None => false,
        });

        let mut lookup = Lookup::asking(|_| panic!("planted"));
        lookup.ask(vec![("one", None)]);
        until(|| matches!(lookup.poll(), Some(Err(error)) if error.contains("stopped")));
    }
}
