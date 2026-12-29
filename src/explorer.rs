//! Questions to Explorer, asked so that it may be slow, hang or be gone (SPEC 6.7, 8).
//!
//! One thread asks them, one after the other: what one question changes, the next one sees. Whoever does not get an answer
//! in time gives up, and the thread goes on with its work. Only one that is stuck for good is left to its fate; another then
//! takes over the rest.
//! Child processes, which have no windows, use [`crate::shell::Desktop`] directly instead.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_TIMEOUT, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::LVM_GETITEMCOUNT;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::shell::{self, Com, Desktop};
use crate::{combine, ui};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    /// Each with the time it may take before its thread counts as stuck.
    jobs: VecDeque<(Duration, Job)>,
    /// The id of the thread that may take them.
    owner: u32,
    /// When the present job should be done.
    due: Option<Instant>,
    /// Threads left to their fate that have not come back yet.
    lost: u32,
}

/// If Explorer hangs for hours, no more threads than these wait for it. The last one keeps its turn until it gets an answer.
const MOST_LOST: u32 = 8;

impl Queue {
    fn is_stuck(&self) -> bool {
        self.lost < MOST_LOST && self.due.is_some_and(|due| due < Instant::now())
    }
}

thread_local!(static QUEUE: RefCell<Option<Arc<Mutex<Queue>>>> = const { RefCell::new(None) });

/// How long Explorer usually gets. Failing is no harm: the next event or the minute timer tries again.
const PATIENCE: u32 = if cfg!(test) { 400 } else { 10_000 };

/// Asks on the desktop thread, which has COM. Fails with whatever the question fails with, or ERROR_TIMEOUT.
pub async fn ask<T: Send + 'static>(question: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    ask_within(PATIENCE, question).await
}

/// For questions that take their time, such as watching a drag, or whose answer is worth nothing later: with a short limit
/// only the asker gives up. A question that nobody waits for any more is not asked; one already asked goes on.
pub async fn ask_within<T: Send + 'static>(milliseconds: u32, question: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    put(milliseconds, milliseconds.max(PATIENCE), question).await
}

/// For what may hang without harm: it is left to its fate after this time, and the questions behind it get their turn.
pub async fn ask_briefly<T: Send + 'static>(milliseconds: u32, question: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    put(milliseconds, milliseconds.saturating_sub(50), question).await
}

/// `stuck`: when the thread that asks it counts as stuck.
async fn put<T: Send + 'static>(milliseconds: u32, stuck: u32, question: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (answer, reply) = ui::channel();
    let job: Job = Box::new(move || {
        if answer.is_wanted() {
            answer.send(question());
        }
    });
    let queue = QUEUE.with_borrow_mut(|q| q.get_or_insert_default().clone());
    let owner = {
        let mut queue = queue.lock().unwrap();
        queue.jobs.push_back((Duration::from_millis(stuck as u64), job));
        if queue.is_stuck() { 0 } else { queue.owner }
    };
    let owner = if owner == 0 { take_over(&queue) } else { owner };
    unsafe { _ = PostThreadMessageW(owner, WM_APP, WPARAM(0), LPARAM(0)) };
    match ui::within(milliseconds, reply).await {
        Some(answer) => answer.expect("a question has panicked"),
        None => {
            let stuck = queue.lock().unwrap().is_stuck();
            if stuck {
                take_over(&queue); // for those behind this one
            }
            Err(ERROR_TIMEOUT.into())
        }
    }
}

/// Starts a thread that takes the jobs from now on.
fn take_over(queue: &Arc<Mutex<Queue>>) -> u32 {
    let (tell, ready) = mpsc::channel();
    let queue = queue.clone();
    std::thread::spawn(move || unsafe {
        let _com = Com::start();
        let mut message = MSG::default();
        _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE); // from now on messages can be sent to this thread
        let me = GetCurrentThreadId();
        {
            let mut queue = queue.lock().unwrap();
            queue.lost += queue.due.is_some() as u32;
            (queue.owner, queue.due) = (me, None);
        }
        _ = tell.send(me);
        loop {
            let job = {
                let mut queue = queue.lock().unwrap();
                if queue.owner != me {
                    queue.lost = queue.lost.saturating_sub(1); // it may have come back just before it was counted
                    return;
                }
                let job = queue.jobs.pop_front();
                queue.due = job.as_ref().map(|job| Instant::now() + job.0);
                job
            };
            match job {
                Some((_, job)) => job(),
                None if GetMessageW(&mut message, None, 0, 0).0 > 0 => _ = DispatchMessageW(&message), // COM needs them handled
                None => return,
            }
        }
    });
    ready.recv().expect("the desktop thread has not started")
}

/// Whether the desktop can be talked to: a starting Explorer shows its taskbar before (SPEC 8.9). One that is asked too early may
/// never answer that question, so it is given up soon.
pub async fn is_ready() -> bool {
    ask_briefly(2000, || Desktop::open().map(drop)).await.is_ok()
}

/// An Explorer that has just started can be talked to before it has all its icons, and those that come later go where it wants them:
/// waits until there are as many as `expected`, or, if there are fewer now, some and no more are coming for half a second.
/// Not for ever, as there may be none: five seconds, or fifteen if it does not answer.
pub async fn icons_are_there(expected: Option<usize>) {
    steady(|| ask_within(1000, || Ok(shell::tell(shell::list_window()?, LVM_GETITEMCOUNT, 0, 0)? as i32)), expected, 50).await
}

async fn steady(mut count: impl AsyncFnMut() -> Result<i32>, expected: Option<usize>, pause: u32) {
    let (mut last, mut same, until) = (0, 0, Instant::now() + Duration::from_secs(15));
    for _ in 0..100 {
        if Instant::now() > until {
            return;
        }
        let now = count().await.unwrap_or(0);
        same = if now == last { same + 1 } else { 0 };
        if now > 0 && (same >= 10 || expected.is_some_and(|expected| now as usize >= expected)) {
            return;
        }
        last = now;
        ui::sleep(pause).await;
    }
}

// These ask only Windows, never Explorer, so any thread may call them.

/// Whether the user is on the desktop rather than in a window.
pub fn desktop_is_in_front() -> bool {
    matches!(shell::class_of(unsafe { GetForegroundWindow() }).as_str(), "Progman" | "WorkerW")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ground {
    /// Nothing else, or only a window of ours that lies on it while icons are held.
    Desktop,
    /// A window of this program.
    Ours,
    Other,
}

pub fn window_at(point: POINT) -> HWND {
    unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) }
}

/// What is to be seen at a point of the screen.
pub fn what_lies_at(point: POINT) -> Ground {
    let window = window_at(point);
    if combine::is_cover(window) || shell::desktop_window().is_ok_and(|desktop| desktop == window) {
        return Ground::Desktop;
    }
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    if process == std::process::id() { Ground::Ours } else { Ground::Other }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Ui, quit, spawn};
    use windows::Win32::Foundation::E_FAIL;

    fn on_ui(task: impl Future<Output = Result<()>> + 'static) {
        let ui = Ui::start().unwrap();
        spawn(async {
            task.await.unwrap();
            quit();
            Ok(())
        });
        ui.run();
    }

    async fn thread() -> Result<u32> {
        ask(|| Ok(unsafe { GetCurrentThreadId() })).await
    }

    fn timed_out<T>(answer: Result<T>) -> bool {
        answer.is_err_and(|e| e.code() == ERROR_TIMEOUT.to_hresult())
    }

    #[test]
    fn giving_up_does_not_disturb_the_others() {
        on_ui(async {
            let first = thread().await?;
            assert!(ask(|| Err::<(), _>(E_FAIL.into())).await.is_err_and(|e| e.code() == E_FAIL));

            let done = Arc::new(Mutex::new(vec![]));
            let (slow, late) = (done.clone(), done.clone());
            spawn(async move {
                ask(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    slow.lock().unwrap().push("slow");
                    Ok(())
                })
                .await
            });
            ui::sleep(30).await;
            assert!(timed_out(ask_within(50, move || Ok(late.lock().unwrap().push("too late"))).await)); // still waiting its turn
            assert_eq!(thread().await?, first); // after the slow one, on the same thread
            assert!(timed_out(ask_within(50, || Ok(std::thread::sleep(Duration::from_millis(150)))).await)); // under way
            assert_eq!(thread().await?, first);
            assert_eq!(*done.lock().unwrap(), ["slow"]);
            Ok(())
        });
    }

    #[test]
    fn a_question_that_hangs_does_not_hold_up_the_others_for_good() {
        on_ui(async {
            let first = thread().await?;
            assert!(timed_out(ask(|| Ok(std::thread::sleep(Duration::from_millis(3000)))).await));
            let start = Instant::now();
            let next = match thread().await {
                Err(_) => thread().await?, // at the very end of the limit it may not have counted as stuck yet
                answer => answer?,
            };
            assert!(next != first && start.elapsed() < Duration::from_millis(1500));

            // One that may take long is not stuck.
            spawn(async { ask_within(5000, || Ok(std::thread::sleep(Duration::from_millis(700)))).await });
            ui::sleep(30).await;
            assert!(timed_out(thread().await));
            ui::sleep(400).await;
            assert_eq!(thread().await?, next);
            Ok(())
        });
    }

    #[test]
    fn a_long_hang_does_not_gather_threads() {
        on_ui(async {
            let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
            for _ in 0..3 * MOST_LOST {
                let gate = open.clone();
                // Each for the question before it, as if nobody had asked for a while.
                QUEUE.with_borrow(|q| q.as_ref().map(|q| q.lock().unwrap().due.as_mut().map(|due| *due = Instant::now())));
                ui::sleep(5).await;
                spawn(async move {
                    _ = ask_within(30, move || {
                        while !gate.load(std::sync::atomic::Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Ok(())
                    })
                    .await;
                    Ok(())
                });
                ui::sleep(40).await;
            }
            let lost = || QUEUE.with_borrow(|q| q.as_ref().unwrap().lock().unwrap().lost);
            assert_eq!(lost(), MOST_LOST);
            open.store(true, std::sync::atomic::Ordering::SeqCst);
            ui::sleep(100).await;
            assert_eq!(lost(), 0);
            thread().await.map(drop)
        });
    }

    #[test]
    fn icons_are_waited_for_until_no_more_are_coming() {
        on_ui(async {
            let still = |before: &[i32], count| [before, &[count; 120]].concat();
            let cases = [
                (still(&[0, 0, 3, 40, 80], 81), None, 5 + 11), (still(&[], 0), None, 100), (still(&[-1, 7, -1], 7), None, 3 + 11),
                (still(&[0, 3, 40, 79], 81), Some(80), 5), (still(&[], 80), Some(80), 1), (still(&[0, 40], 70), Some(80), 2 + 11), // one has been deleted
            ];
            for (counts, expected, asked) in cases {
                let mut next = counts.iter();
                steady(async || match next.next() { Some(-1) => Err(E_FAIL.into()), count => Ok(*count.unwrap()) }, expected, 1).await;
                assert_eq!(counts.len() - next.len(), asked, "{:?} {expected:?}", &counts[..6]);
            }
            Ok(())
        });
    }
}
