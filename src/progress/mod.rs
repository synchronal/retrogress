use crate::Error;
use crate::terminal::TerminalProgress;
use console::{Key, Term};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// A reference to a specific progress bar.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Ref(usize);

impl Ref {
    /// May be used by implementers of new progress bar behaviors
    /// when a new progress bar is appended to the console.
    pub fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(1);
        Self(COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for Ref {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#Ref<{}>", self.0)
    }
}

/// Panics for a reference that was never appended or has already
/// finished, so every implementation reports misuse the same way.
#[cold]
#[track_caller]
pub(crate) fn unknown_bar(reference: Ref) -> ! {
    panic!("unknown progress bar {reference}")
}

/// Progress is a trait that may be implemented to create new progress bar
/// behaviors. Its normal usage is as a `Box<dyn Progress>` that can be
/// put into a `ProgressBar`.
pub trait Progress: Send + Sync {
    /// Append a new progress bar to the console. Returns a `usize` that
    /// serves as a reference to the progress bar in other functions.
    fn append(&mut self, msg: &str) -> Ref;
    /// Called after prompt input is received.
    fn clear_prompt(&mut self);
    /// Mark the given progress bar as failed. The reference must not be
    /// used afterwards.
    fn failed(&mut self, references: Ref);
    /// Hides the given progress bar.
    fn hide(&mut self, reference: Ref);
    /// Prints a line of text above a progress bar, without interrupted it.
    /// Helpful when capturing output from commands to show to users.
    fn println(&mut self, reference: Ref, msg: &str);
    /// Prints a line above all progress bars.
    fn print_inline(&mut self, msg: &str);
    /// Prints out the message as a prompt. Ensures that the entire prompt
    /// is printed.
    fn prompt(&mut self, msg: &str);
    /// Function to rerender the progress bar. This will be called on a
    /// regular interval.
    fn render(&mut self);
    /// Update the message shown for a progress bar.
    fn set_message(&mut self, reference: Ref, msg: String);
    /// When input is received during a prompt, the current state of the
    /// received input will be passed into this on each key press.
    fn set_prompt_input(&mut self, input: String);
    /// Shows the given progress bar.
    fn show(&mut self, reference: Ref);
    /// Mark the given progress bar as succeeded. The reference must not be
    /// used afterwards.
    fn succeeded(&mut self, reference: Ref);
}

const TICK: Duration = Duration::from_millis(80);

#[derive(Clone)]
pub struct ProgressBar {
    progress: Arc<Mutex<Box<dyn Progress>>>,
    terminal: Arc<Mutex<TerminalProgress>>,
    _workers: Arc<Workers>,
}

/// The render thread, shut down when the last `ProgressBar` clone drops.
struct Workers {
    shutdown: Sender<()>,
    renderer: Option<JoinHandle<()>>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        let _ = self.shutdown.send(());

        if let Some(renderer) = self.renderer.take() {
            let _ = renderer.join();
        }

        let _ = Term::stdout().show_cursor();
        let _ = Term::stderr().show_cursor();
    }
}

impl std::fmt::Debug for ProgressBar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressBar").finish_non_exhaustive()
    }
}

impl From<Box<dyn Progress>> for ProgressBar {
    fn from(bar: Box<dyn Progress>) -> Self {
        Self::new(bar)
    }
}

impl ProgressBar {
    pub fn new(bar: Box<dyn Progress>) -> Self {
        Self::with_terminal(bar, TerminalProgress::detect())
    }

    fn with_terminal(bar: Box<dyn Progress>, terminal: TerminalProgress) -> Self {
        let _ = Term::stdout().hide_cursor();
        let _ = Term::stderr().hide_cursor();

        let (shutdown, receiver) = mpsc::channel();
        let progress = Arc::new(Mutex::new(bar));
        let terminal = Arc::new(Mutex::new(terminal));

        let renderer_progress = Arc::clone(&progress);
        let renderer_terminal = Arc::clone(&terminal);
        let renderer = thread::spawn(move || {
            Self::start_renderer(renderer_progress, renderer_terminal, receiver);
        });

        Self {
            progress,
            terminal,
            _workers: Arc::new(Workers {
                shutdown,
                renderer: Some(renderer),
            }),
        }
    }

    /// Sets the number of steps and shows progress through them in the
    /// terminal's tab, title bar or taskbar, on terminals that support
    /// `OSC 9;4`. Each bar that succeeds or fails, from the start, counts
    /// as a step. After a failure, the terminal shows its error state.
    /// While [`ProgressBar::prompt`] waits for input, it shows its paused
    /// state.
    ///
    /// The terminal's progress clears when the last clone of this
    /// `ProgressBar` drops, on panic, and on Ctrl-C (on Unix).
    ///
    /// ```rust
    /// use retrogress::{ProgressBar, Sync};
    ///
    /// let mut progress = ProgressBar::new(Sync::boxed());
    /// progress.set_total(2);
    /// let pb = progress.append("step 1");
    /// progress.succeeded(pb); // 50%
    /// ```
    pub fn set_total(&mut self, total: usize) {
        self.terminal.lock().unwrap().set_total(total)
    }
    /// Changes the number of steps set with [`ProgressBar::set_total`],
    /// such as when steps are found or dropped along the way. Starts from
    /// 0 when no total is set.
    pub fn adjust_total(&mut self, delta: isize) {
        self.terminal.lock().unwrap().adjust_total(delta)
    }
    /// Tells retrogress in `command`, and in the processes it starts, to
    /// leave the terminal's progress to this bar, while this bar shows it.
    /// Without this, a nested retrogress process may overwrite it.
    ///
    /// ```rust,no_run
    /// use retrogress::{ProgressBar, Sync};
    /// use std::process::Command;
    ///
    /// let progress = ProgressBar::new(Sync::boxed());
    /// let status = progress.nest(Command::new("echo").arg("hi")).status();
    /// ```
    ///
    /// See also [`claim_terminal_progress`](crate::claim_terminal_progress).
    pub fn nest<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        self.terminal.lock().unwrap().nest(command)
    }

    pub fn append(&mut self, msg: &str) -> Ref {
        self.progress.lock().unwrap().append(msg)
    }
    pub fn failed(&mut self, reference: Ref) {
        self.progress.lock().unwrap().failed(reference);
        self.terminal.lock().unwrap().finish_step(true);
    }
    pub fn hide(&mut self, reference: Ref) {
        self.progress.lock().unwrap().hide(reference)
    }
    pub fn println(&mut self, reference: Ref, msg: &str) {
        self.progress.lock().unwrap().println(reference, msg)
    }
    pub fn print_inline(&mut self, msg: &str) {
        let mut progress = self.progress.lock().unwrap();
        progress.print_inline(msg);
        progress.render();
    }
    pub fn prompt(&mut self, msg: &str) -> Result<String, Error> {
        self.progress.lock().unwrap().prompt(msg);
        let result = self.paused(Self::read_input);
        self.progress.lock().unwrap().clear_prompt();
        result.map(|input| input.trim().to_string())
    }
    pub fn set_message(&mut self, reference: Ref, msg: String) {
        self.progress.lock().unwrap().set_message(reference, msg)
    }
    pub fn show(&mut self, reference: Ref) {
        self.progress.lock().unwrap().show(reference)
    }
    pub fn succeeded(&mut self, reference: Ref) {
        self.progress.lock().unwrap().succeeded(reference);
        self.terminal.lock().unwrap().finish_step(false);
    }

    /// Shows the terminal's paused state while `f` runs.
    fn paused<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.terminal.lock().unwrap().set_paused(true);
        let result = f(self);
        self.terminal.lock().unwrap().set_paused(false);
        result
    }

    /// Renders once per tick, returning as soon as shutdown is signalled.
    fn start_renderer(
        progress: Arc<Mutex<Box<dyn Progress>>>,
        terminal: Arc<Mutex<TerminalProgress>>,
        shutdown: Receiver<()>,
    ) {
        while let Err(RecvTimeoutError::Timeout) = shutdown.recv_timeout(TICK) {
            progress.lock().unwrap().render();
            terminal.lock().unwrap().refresh();
        }
    }

    fn read_input(&mut self) -> Result<String, Error> {
        let mut input = String::new();

        loop {
            match Term::stdout().read_key() {
                Ok(key) => match key {
                    Key::Enter => break,
                    Key::Char('\x03') => {
                        input.clear();
                        self.progress
                            .lock()
                            .unwrap()
                            .set_prompt_input(input.clone());
                        return Err(Error::Interrupted);
                    }
                    Key::Char('\x15') => {
                        input.clear();
                        self.progress
                            .lock()
                            .unwrap()
                            .set_prompt_input(input.clone());
                    }
                    Key::Char(c) => {
                        input.push(c);
                        self.progress
                            .lock()
                            .unwrap()
                            .set_prompt_input(input.clone());
                    }
                    Key::Backspace => {
                        if !input.is_empty() {
                            input.pop();
                            self.progress
                                .lock()
                                .unwrap()
                                .set_prompt_input(input.clone());
                        }
                    }
                    Key::UnknownEscSeq(seq) if seq == ['\x7f'] => {
                        let trimmed = input.trim_end();
                        let end = trimmed
                            .rfind(char::is_whitespace)
                            .map(|i| i + 1)
                            .unwrap_or(0);
                        input.truncate(end);
                        self.progress
                            .lock()
                            .unwrap()
                            .set_prompt_input(input.clone());
                    }
                    _ => {}
                },
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    return Err(Error::Interrupted);
                }
                Err(e) => return Err(Error::IO(e)),
            }
        }
        Ok(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::recording::Recorder;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockProgress {
        appended: Arc<Mutex<Vec<(Ref, String)>>>,
        failed_refs: Arc<Mutex<Vec<Ref>>>,
        hidden_refs: Arc<Mutex<Vec<Ref>>>,
        println_calls: Arc<Mutex<Vec<(Ref, String)>>>,
        prompt_calls: Arc<Mutex<Vec<String>>>,
        set_message_calls: Arc<Mutex<Vec<(Ref, String)>>>,
        shown_refs: Arc<Mutex<Vec<Ref>>>,
        inline_calls: Arc<Mutex<Vec<String>>>,
        succeeded_refs: Arc<Mutex<Vec<Ref>>>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
        renders: Arc<AtomicUsize>,
    }

    impl MockProgress {
        fn new() -> Self {
            Self::default()
        }
    }

    impl Drop for MockProgress {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Progress for MockProgress {
        fn append(&mut self, msg: &str) -> Ref {
            let reference = Ref::new();
            self.appended
                .lock()
                .unwrap()
                .push((reference, msg.to_string()));
            reference
        }

        fn clear_prompt(&mut self) {}

        fn failed(&mut self, reference: Ref) {
            self.failed_refs.lock().unwrap().push(reference);
        }

        fn hide(&mut self, reference: Ref) {
            self.hidden_refs.lock().unwrap().push(reference);
        }

        fn println(&mut self, reference: Ref, msg: &str) {
            self.println_calls
                .lock()
                .unwrap()
                .push((reference, msg.to_string()));
        }

        fn print_inline(&mut self, msg: &str) {
            self.inline_calls.lock().unwrap().push(msg.to_string());
        }

        fn prompt(&mut self, msg: &str) {
            self.prompt_calls.lock().unwrap().push(msg.to_string());
        }

        fn render(&mut self) {
            self.renders.fetch_add(1, Ordering::SeqCst);
        }

        fn set_message(&mut self, reference: Ref, msg: String) {
            self.set_message_calls
                .lock()
                .unwrap()
                .push((reference, msg));
        }

        fn set_prompt_input(&mut self, _input: String) {}

        fn show(&mut self, reference: Ref) {
            self.shown_refs.lock().unwrap().push(reference);
        }

        fn succeeded(&mut self, reference: Ref) {
            self.succeeded_refs.lock().unwrap().push(reference);
        }
    }

    #[test]
    #[should_panic(expected = "unknown progress bar #Ref<")]
    fn unknown_bar_names_the_reference() {
        unknown_bar(Ref::new());
    }

    #[test]
    fn ref_new_generates_unique_ids() {
        let ref1 = Ref::new();
        let ref2 = Ref::new();
        let ref3 = Ref::new();

        assert_ne!(ref1, ref2);
        assert_ne!(ref2, ref3);
        assert_ne!(ref1, ref3);
    }

    #[test]
    fn ref_default_creates_new_ref() {
        let ref1 = Ref::default();
        let ref2 = Ref::default();

        assert_ne!(ref1, ref2);
    }

    #[test]
    fn ref_is_copy_and_clone() {
        let ref1 = Ref::new();
        let ref2 = ref1; // Copy
        let ref3 = ref1; // Clone

        assert_eq!(ref1, ref2);
        assert_eq!(ref1, ref3);
        assert_eq!(ref2, ref3);
    }

    #[test]
    fn progress_bar_append_delegates_to_implementation() {
        let mock = MockProgress::new();
        let appended_calls = Arc::clone(&mock.appended);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let ref1 = progress_bar.append("test message 1");
        let ref2 = progress_bar.append("test message 2");

        let calls = appended_calls.lock().unwrap();
        assert_eq!(
            *calls,
            vec![
                (ref1, "test message 1".to_string()),
                (ref2, "test message 2".to_string())
            ]
        );
    }

    #[test]
    fn progress_bar_failed_delegates_to_implementation() {
        let mock = MockProgress::new();
        let failed_calls = Arc::clone(&mock.failed_refs);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.failed(reference);

        let calls = failed_calls.lock().unwrap();
        assert_eq!(*calls, vec![reference]);
    }

    #[test]
    fn progress_bar_succeeded_delegates_to_implementation() {
        let mock = MockProgress::new();
        let succeeded_calls = Arc::clone(&mock.succeeded_refs);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.succeeded(reference);

        let calls = succeeded_calls.lock().unwrap();
        assert_eq!(*calls, vec![reference]);
    }

    #[test]
    fn progress_bar_hide_delegates_to_implementation() {
        let mock = MockProgress::new();
        let hidden_calls = Arc::clone(&mock.hidden_refs);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.hide(reference);

        let calls = hidden_calls.lock().unwrap();
        assert_eq!(*calls, vec![reference]);
    }

    #[test]
    fn progress_bar_show_delegates_to_implementation() {
        let mock = MockProgress::new();
        let shown_calls = Arc::clone(&mock.shown_refs);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.show(reference);

        let calls = shown_calls.lock().unwrap();
        assert_eq!(*calls, vec![reference]);
    }

    #[test]
    fn progress_bar_println_delegates_to_implementation() {
        let mock = MockProgress::new();
        let println_calls = Arc::clone(&mock.println_calls);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.println(reference, "test output");

        let calls = println_calls.lock().unwrap();
        assert_eq!(*calls, vec![(reference, "test output".to_string())]);
    }

    #[test]
    fn progress_bar_set_message_delegates_to_implementation() {
        let mock = MockProgress::new();
        let set_message_calls = Arc::clone(&mock.set_message_calls);
        let mut progress_bar = ProgressBar::new(Box::new(mock));

        let reference = Ref::new();
        progress_bar.set_message(reference, "updated message".to_string());

        let calls = set_message_calls.lock().unwrap();
        assert_eq!(*calls, vec![(reference, "updated message".to_string())]);
    }

    #[test]
    fn progress_bar_debug_trait() {
        let mock = MockProgress::new();
        let progress_bar = ProgressBar::new(Box::new(mock));
        let debug_str = format!("{progress_bar:?}");
        assert!(debug_str.contains("ProgressBar"));
    }

    #[test]
    fn progress_bar_from_boxed_progress() {
        let mock = MockProgress::new();
        let boxed: Box<dyn Progress> = Box::new(mock);
        let mut progress_bar = ProgressBar::from(boxed);
        let _ref = progress_bar.append("test");
    }

    #[test]
    fn progress_bar_is_send_and_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        assert_send::<ProgressBar>();
        assert_sync::<ProgressBar>();
    }

    #[test]
    fn progress_bar_shuts_down_when_last_clone_drops_on_another_thread() {
        let mock = MockProgress::new();
        let dropped = Arc::clone(&mock.dropped);
        let progress_bar = ProgressBar::new(Box::new(mock));
        let cloned = progress_bar.clone();

        drop(progress_bar);
        assert!(!dropped.load(Ordering::SeqCst));

        thread::spawn(move || drop(cloned)).join().unwrap();
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn progress_bar_renders_periodically() {
        let mock = MockProgress::new();
        let renders = Arc::clone(&mock.renders);
        let progress_bar = ProgressBar::new(Box::new(mock));

        thread::sleep(Duration::from_millis(300));
        drop(progress_bar);

        assert!(renders.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn progress_bar_drop_does_not_wait_for_next_tick() {
        let progress_bar = ProgressBar::new(Box::new(MockProgress::new()));

        let start = std::time::Instant::now();
        drop(progress_bar);

        assert!(start.elapsed() < Duration::from_millis(40));
    }

    #[test]
    fn progress_bar_clone() {
        let mock = MockProgress::new();
        let progress_bar = ProgressBar::new(Box::new(mock));
        let cloned_progress_bar = progress_bar.clone();

        drop(progress_bar);
        drop(cloned_progress_bar);
    }

    /// The reports a terminal was sent, without refresh repeats.
    fn terminal_reports(sent: &Recorder) -> Vec<String> {
        let mut reports = sent.reports();
        reports.dedup();
        reports
    }

    #[test]
    fn progress_bar_shows_finished_steps_in_terminal_until_last_clone_drops() {
        let (terminal, sent) = TerminalProgress::recording();
        let mut progress_bar = ProgressBar::with_terminal(Box::new(MockProgress::new()), terminal);
        let cloned = progress_bar.clone();

        progress_bar.set_total(2);
        let first = progress_bar.append("First");
        progress_bar.succeeded(first);
        progress_bar.adjust_total(1);
        drop(progress_bar);
        assert_eq!(terminal_reports(&sent), ["1;0", "1;50", "1;33"]);

        drop(cloned);
        assert_eq!(terminal_reports(&sent), ["1;0", "1;50", "1;33", "0;"]);
    }

    #[test]
    fn progress_bar_shows_error_as_soon_as_a_parallel_bar_fails() {
        let (terminal, sent) = TerminalProgress::recording();
        let mut progress_bar = ProgressBar::with_terminal(crate::Parallel::boxed(), terminal);
        progress_bar.set_total(2);
        let running = progress_bar.append("Running");
        let failing = progress_bar.append("Failing");

        progress_bar.failed(failing);
        assert_eq!(terminal_reports(&sent), ["1;0", "2;50"]);

        progress_bar.succeeded(running);
        drop(progress_bar);
        assert_eq!(terminal_reports(&sent), ["1;0", "2;50", "2;100", "0;"]);
    }

    #[test]
    fn progress_bar_shows_paused_state_while_waiting_on_input() {
        let (terminal, sent) = TerminalProgress::recording();
        let mut progress_bar = ProgressBar::with_terminal(Box::new(MockProgress::new()), terminal);
        progress_bar.set_total(2);

        let during = progress_bar.paused(|_| terminal_reports(&sent));

        assert_eq!(during, ["1;0", "4;0"]);
        assert_eq!(terminal_reports(&sent), ["1;0", "4;0", "1;0"]);
    }

    #[test]
    fn progress_bar_nest_marks_commands_while_terminal_shows_progress() {
        let (terminal, _sent) = TerminalProgress::recording();
        let mut progress_bar = ProgressBar::with_terminal(Box::new(MockProgress::new()), terminal);
        let mut before = Command::new("true");
        progress_bar.nest(&mut before);

        progress_bar.set_total(1);
        let mut during = Command::new("true");
        progress_bar.nest(&mut during);

        assert_eq!(before.get_envs().count(), 0);
        assert_eq!(during.get_envs().count(), 1);
    }
}
