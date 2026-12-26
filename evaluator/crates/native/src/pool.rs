//! Helper threads for pure work: a value in, a value out. They must not touch the evaluator's heap.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::Builder;

const STACK_BYTES: usize = 2 << 20;

/// The threads end when the pool is dropped, or with the process.
pub struct Pool<I, O> {
    work: fn(I) -> O,
    /// How many threads the system gave. If there are none, `submit` does the work.
    threads: usize,
    jobs: Sender<(u64, I)>,
    results: Receiver<(u64, O)>,
    /// Results that came before their `wait`.
    early: HashMap<u64, O>,
    next: u64,
}

/// A job's number. Each one is waited for once.
pub struct Ticket(u64);

impl<I: Send + 'static, O: Send + 'static> Pool<I, O> {
    pub fn new(threads: usize, work: fn(I) -> O) -> Pool<I, O> {
        let (jobs, taken) = channel::<(u64, I)>();
        let (done, results) = channel();
        let taken = Arc::new(Mutex::new(taken));
        let start = |_: &usize| {
            let (taken, done) = (Arc::clone(&taken), done.clone());
            let thread = Builder::new().stack_size(STACK_BYTES).spawn(move || {
                crate::fault::use_signal_stack();
                loop {
                    let next = taken.lock().unwrap().recv();
                    let Ok((number, input)) = next else { return };
                    if done.send((number, work(input))).is_err() {
                        return;
                    }
                }
            });
            thread.is_ok()
        };
        let threads = (0..threads).filter(start).count();
        Pool { work, threads, jobs, results, early: HashMap::new(), next: 0 }
    }

    pub fn submit(&mut self, input: I) -> Ticket {
        self.next += 1;
        if self.threads == 0 {
            self.early.insert(self.next, (self.work)(input));
        } else {
            assert!(self.jobs.send((self.next, input)).is_ok(), "the threads have ended");
        }
        Ticket(self.next)
    }

    pub fn wait(&mut self, ticket: Ticket) -> O {
        if let Some(output) = self.early.remove(&ticket.0) {
            return output;
        }
        loop {
            let (number, output) = self.results.recv().expect("the threads have ended");
            if number == ticket.0 {
                return output;
            }
            self.early.insert(number, output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_in_any_order() {
        for threads in [3, 0] {
            let mut pool = Pool::new(threads, |bytes: Vec<u8>| crate::sha256::sha256(&bytes));
            let mut tickets: Vec<Ticket> = (0..200u8).map(|i| pool.submit(vec![i; 100 * i as usize])).collect();
            for i in (0..200u8).rev() {
                assert_eq!(pool.wait(tickets.pop().unwrap()), crate::sha256::sha256(&vec![i; 100 * i as usize]));
            }
        }
    }
}
