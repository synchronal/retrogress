//! Overall progress shown by the terminal itself, in its tab, title bar or
//! taskbar, with ConEmu's `OSC 9;4` sequence.

use std::io::{IsTerminal, Write};
use std::process::Command;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Set to `0` to keep retrogress from showing progress in the terminal, or
/// to `1` to show it in a terminal retrogress doesn't recognize.
const SETTING_ENV: &str = "RETROGRESS_TERM_PROGRESS";
/// The pid of the process that shows progress in the terminal. Retrogress
/// in any other process leaves the terminal's progress to it.
const OWNER_ENV: &str = "RETROGRESS_TERM_PROGRESS_OWNER";

/// How often unchanged progress is sent again. Ghostty drops progress that
/// hasn't been updated for about 15 seconds.
const REFRESH: Duration = Duration::from_secs(1);

const CLEAR: &[u8] = b"\x1b]9;4;0;\x1b\\";
const CLEAR_THROUGH_TMUX: &[u8] = b"\x1bPtmux;\x1b\x1b]9;4;0;\x1b\x1b\\\x1b\\";

/// How many bars show progress on stderr. Read by the panic hook and the
/// SIGINT handler, which can't take locks.
static SHOWING: AtomicUsize = AtomicUsize::new(0);
/// Whether progress on stderr goes through tmux, so clearing it must too.
static THROUGH_TMUX: AtomicBool = AtomicBool::new(false);
/// Set once a panic has cleared the progress on stderr, so bars on other
/// threads don't show it again before the process exits.
static SILENCED: AtomicBool = AtomicBool::new(false);

/// How progress reports reach the terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Route {
    Direct,
    /// Wrapped for tmux to pass on to the terminal it runs in.
    Tmux,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Clear,
    Normal(u8),
    Error(u8),
    Paused(u8),
}

impl State {
    fn sequence(self, route: Route) -> Vec<u8> {
        let report = match self {
            State::Clear => "\x1b]9;4;0;\x1b\\".to_string(),
            State::Normal(percent) => format!("\x1b]9;4;1;{percent}\x1b\\"),
            State::Error(percent) => format!("\x1b]9;4;2;{percent}\x1b\\"),
            State::Paused(percent) => format!("\x1b]9;4;4;{percent}\x1b\\"),
        };
        match route {
            Route::Direct => report.into_bytes(),
            // tmux passes this on when `allow-passthrough` is on.
            Route::Tmux => {
                format!("\x1bPtmux;{}\x1b\\", report.replace('\x1b', "\x1b\x1b")).into_bytes()
            }
        }
    }
}

/// Where progress reports are written.
struct Output {
    route: Route,
    writer: Box<dyn Write + Send>,
    /// Whether `writer` is stderr, which the panic hook and the SIGINT
    /// handler clear.
    stderr: bool,
}

/// Progress through a number of steps, shown in the terminal when it
/// supports it. Clears the terminal's progress when dropped.
pub(crate) struct TerminalProgress {
    /// Where progress goes, or `None` when the terminal can't show it.
    output: Option<Output>,
    total: Option<usize>,
    done: usize,
    failed: bool,
    /// Whether progress waits on the user, such as for prompt input.
    paused: bool,
    /// What the terminal shows, and when it was sent.
    shown: Option<(State, Instant)>,
}

impl TerminalProgress {
    /// Shows progress on stderr when it is a terminal that supports it.
    pub(crate) fn detect() -> Self {
        let route = if std::io::stderr().is_terminal() {
            route(|name| std::env::var(name).ok(), std::process::id())
        } else {
            None
        };
        Self::on_stderr(route)
    }

    fn on_stderr(route: Option<Route>) -> Self {
        Self::new(route.map(|route| Output {
            route,
            writer: Box::new(std::io::stderr()),
            stderr: true,
        }))
    }

    fn new(output: Option<Output>) -> Self {
        Self {
            output,
            total: None,
            done: 0,
            failed: false,
            paused: false,
            shown: None,
        }
    }

    pub(crate) fn set_total(&mut self, total: usize) {
        self.total = Some(total);
        self.show();
    }

    /// Changes the total by `delta`, starting from 0 when it isn't set.
    pub(crate) fn adjust_total(&mut self, delta: isize) {
        self.set_total(self.total.unwrap_or(0).saturating_add_signed(delta));
    }

    /// Counts a finished step. After a failed one, progress stays in the
    /// error state.
    pub(crate) fn finish_step(&mut self, failed: bool) {
        self.done += 1;
        self.failed |= failed;
        self.show();
    }

    /// Shows the paused state while `paused`, overriding the error state.
    pub(crate) fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.show();
    }

    /// Sends unchanged progress again once `REFRESH` has passed.
    pub(crate) fn refresh(&mut self) {
        if let Some((state, sent)) = self.shown
            && sent.elapsed() >= REFRESH
        {
            self.send(state);
        }
    }

    /// Tells retrogress in `command` to leave the terminal's progress to
    /// this process, while it shows progress.
    pub(crate) fn nest<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        if self.shown.is_some() {
            command.env(OWNER_ENV, std::process::id().to_string());
        }
        command
    }

    fn state(&self) -> Option<State> {
        let total = self.total?;
        let percent = if total == 0 {
            100
        } else {
            (self.done.min(total) as u128 * 100 / total as u128) as u8
        };
        Some(if self.paused {
            State::Paused(percent)
        } else if self.failed {
            State::Error(percent)
        } else {
            State::Normal(percent)
        })
    }

    fn show(&mut self) {
        let Some(state) = self.state() else { return };
        if self.shown.map(|(shown, _)| shown) != Some(state) {
            self.send(state);
        }
    }

    fn send(&mut self, state: State) {
        let Some(output) = &mut self.output else {
            return;
        };
        let showing = state != State::Clear;
        if output.stderr {
            if SILENCED.load(Ordering::SeqCst) {
                return;
            }
            // Count this bar before the terminal shows anything, so a panic
            // or Ctrl-C from here on clears it.
            if showing && self.shown.is_none() {
                THROUGH_TMUX.store(output.route == Route::Tmux, Ordering::SeqCst);
                SHOWING.fetch_add(1, Ordering::SeqCst);
                install_hooks();
            }
        }

        let _ = output.writer.write_all(&state.sequence(output.route));
        let _ = output.writer.flush();

        if output.stderr && !showing && self.shown.is_some() {
            SHOWING.fetch_sub(1, Ordering::SeqCst);
        }
        self.shown = showing.then(|| (state, Instant::now()));
    }
}

impl Drop for TerminalProgress {
    fn drop(&mut self) {
        if self.shown.is_some() {
            self.send(State::Clear);
        }
    }
}

/// How progress reaches the terminal, or `None` when it can't or shouldn't
/// be shown there. `env` looks up an environment variable.
fn route(env: impl Fn(&str) -> Option<String>, pid: u32) -> Option<Route> {
    let setting = env(SETTING_ENV);
    if matches!(setting.as_deref(), Some("0" | "false" | "off")) {
        return None;
    }
    if env(OWNER_ENV).is_some_and(|owner| owner != pid.to_string()) {
        return None;
    }
    if env("TERM").as_deref() == Some("dumb") {
        return None;
    }
    let forced = matches!(setting.as_deref(), Some("1" | "true" | "on"));

    if env("TMUX").is_none() {
        return (forced || shows_progress(&env)).then_some(Route::Direct);
    }
    // tmux 3.7 shows progress itself, and passes it on to terminals that
    // support it.
    if env("TERM_PROGRAM").as_deref() == Some("tmux")
        && env("TERM_PROGRAM_VERSION").is_some_and(|version| tmux_shows_progress(&version))
    {
        return Some(Route::Direct);
    }
    // Older tmux drops progress unless it is wrapped for passthrough. tmux
    // sets its own TERM and TERM_PROGRAM, so check what the outer terminal
    // left in tmux's environment.
    let outer = forced
        || shows_progress(&env)
        || env("GHOSTTY_RESOURCES_DIR").is_some()
        || env("WEZTERM_EXECUTABLE").is_some();
    outer.then_some(Route::Tmux)
}

/// Whether the terminal is known to show `OSC 9;4` progress. Follows
/// anstyle-progress 0.1.6, which cargo uses.
fn shows_progress(env: &impl Fn(&str) -> Option<String>) -> bool {
    // iTerm2 lists P in TERM_FEATURES from 3.6.6. Earlier versions show
    // OSC 9 as a notification.
    env("TERM_FEATURES").is_some_and(|features| has_feature(&features, "P"))
        || matches!(
            env("TERM_PROGRAM").as_deref(),
            Some("ghostty" | "WezTerm" | "herdr")
        )
        || env("TERM").as_deref() == Some("xterm-ghostty")
        || env("WT_SESSION").is_some()
        || env("ConEmuANSI").as_deref() == Some("ON")
        || env("PTYXIS_VERSION")
            .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
            .is_some_and(|major| major >= 48)
        || env("KONSOLE_VERSION")
            .and_then(|version| version.parse::<u32>().ok())
            .is_some_and(|version| version >= 260400)
}

/// Whether iTerm2's `TERM_FEATURES` lists `feature`. Each feature is an
/// uppercase letter, followed by any lowercase letters and digits.
fn has_feature(features: &str, feature: &str) -> bool {
    let mut code = String::new();
    for c in features.chars().take_while(char::is_ascii_alphanumeric) {
        if c.is_ascii_uppercase() {
            if code == feature {
                return true;
            }
            code.clear();
        }
        code.push(c);
    }
    code == feature
}

/// Whether a tmux version, such as `3.7` or `3.7b`, shows progress.
fn tmux_shows_progress(version: &str) -> bool {
    let Some((major, minor)) = version.split_once('.') else {
        return false;
    };
    let minor = minor.trim_end_matches(|c: char| c.is_ascii_lowercase());
    match (major.parse::<u32>(), minor.parse::<u32>()) {
        (Ok(major), Ok(minor)) => (major, minor) >= (3, 7),
        _ => false,
    }
}

/// Clears the progress on stderr on panic and on Ctrl-C. Installed the
/// first time a bar shows progress there.
fn install_hooks() {
    static HOOKS: Once = Once::new();
    // Replacing the panic hook panics on a panicking thread.
    if std::thread::panicking() {
        return;
    }
    HOOKS.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            clear_now(true, |sequence| {
                let _ = std::io::stderr().write_all(sequence);
            });
            previous(info);
        }));
        #[cfg(unix)]
        interrupt::install();
    });
}

/// Clears the progress on stderr from the panic hook or the SIGINT
/// handler, without taking locks. `silence` keeps it from showing again.
fn clear_now(silence: bool, write: impl FnOnce(&[u8])) {
    if SHOWING.load(Ordering::SeqCst) == 0 {
        return;
    }
    if silence {
        SILENCED.store(true, Ordering::SeqCst);
    }
    write(if THROUGH_TMUX.load(Ordering::SeqCst) {
        CLEAR_THROUGH_TMUX
    } else {
        CLEAR
    });
}

/// Makes this process the owner of the terminal's progress, so retrogress
/// in its descendant processes leaves the progress to it.
/// [`ProgressBar::nest`](crate::ProgressBar::nest) does this for one
/// command, without `unsafe`.
///
/// Does nothing when this process already runs under another owner.
///
/// # Safety
///
/// Calls [`std::env::set_var`], with the same requirements: no other
/// thread may read or write the environment while it runs, including
/// through libc (`getenv`, DNS lookups, and so on). Call it at the start
/// of `main`, before starting any threads, including the one a
/// [`ProgressBar`](crate::ProgressBar) starts.
pub unsafe fn claim_terminal_progress() {
    if std::env::var_os(OWNER_ENV).is_none() {
        // SAFETY: the caller guarantees that nothing else uses the
        // environment meanwhile.
        unsafe { std::env::set_var(OWNER_ENV, std::process::id().to_string()) };
    }
}

#[cfg(unix)]
mod interrupt {
    use std::ptr;
    use std::sync::OnceLock;

    /// How SIGINT was handled before, put back when it arrives.
    static PREVIOUS: OnceLock<libc::sigaction> = OnceLock::new();

    /// Clears the progress on stderr on Ctrl-C, then hands SIGINT on to
    /// how it was handled before: by default, ending the process. An
    /// ignored SIGINT stays ignored.
    pub(super) fn install() {
        // SAFETY: the `sigaction` structs are valid for the calls, and
        // `on_interrupt` only makes async-signal-safe calls.
        unsafe {
            let mut previous: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGINT, ptr::null(), &mut previous) != 0
                || previous.sa_sigaction == libc::SIG_IGN
                || PREVIOUS.set(previous).is_err()
            {
                return;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGINT, &action, ptr::null_mut());
        }
    }

    /// Runs as a signal handler, so it only makes async-signal-safe calls:
    /// `write`, `sigaction` and `raise`. They only change `errno` when they
    /// fail.
    extern "C" fn on_interrupt(signal: libc::c_int) {
        super::clear_now(false, |sequence| {
            // SAFETY: `sequence` is valid for its length.
            let _ = unsafe {
                libc::write(
                    libc::STDERR_FILENO,
                    sequence.as_ptr().cast(),
                    sequence.len(),
                )
            };
        });
        if let Some(previous) = PREVIOUS.get() {
            // SAFETY: `previous` came from `sigaction`. SIGINT is blocked
            // while this handler runs, so the raised signal waits for it to
            // return, then goes to the previous handler.
            unsafe {
                libc::sigaction(signal, previous, ptr::null_mut());
                libc::raise(signal);
            }
        }
    }
}

/// Records what a `TerminalProgress` sends, for tests.
#[cfg(test)]
pub(crate) mod recording {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Recorder {
        pub(crate) fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }

        pub(crate) fn reports(&self) -> Vec<String> {
            reports(&self.bytes())
        }
    }

    /// The progress reports in `bytes`, as `state;percent`.
    pub(crate) fn reports(bytes: &[u8]) -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .split("\x1b]9;4;")
            .skip(1)
            .map(|report| report.split("\x1b\\").next().unwrap().to_string())
            .collect()
    }

    impl TerminalProgress {
        /// A terminal that shows progress, recording what it is sent.
        pub(crate) fn recording() -> (Self, Recorder) {
            Self::recording_through(Route::Direct)
        }

        pub(super) fn recording_through(route: Route) -> (Self, Recorder) {
            let recorder = Recorder::default();
            let terminal = Self::new(Some(Output {
                route,
                writer: Box::new(recorder.clone()),
                stderr: false,
            }));
            (terminal, recorder)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::recording::reports;
    use super::*;

    #[test]
    fn state_sequences() {
        assert_eq!(
            State::Normal(42).sequence(Route::Direct),
            b"\x1b]9;4;1;42\x1b\\"
        );
        assert_eq!(
            State::Error(7).sequence(Route::Direct),
            b"\x1b]9;4;2;7\x1b\\"
        );
        assert_eq!(
            State::Paused(50).sequence(Route::Direct),
            b"\x1b]9;4;4;50\x1b\\"
        );
        assert_eq!(State::Clear.sequence(Route::Direct), CLEAR);
        assert_eq!(State::Clear.sequence(Route::Tmux), CLEAR_THROUGH_TMUX);
        assert_eq!(
            State::Normal(5).sequence(Route::Tmux),
            b"\x1bPtmux;\x1b\x1b]9;4;1;5\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn steps_advance_progress_and_drop_clears_it() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.set_total(3);
        terminal.finish_step(false);
        terminal.finish_step(false);
        terminal.finish_step(false);
        drop(terminal);

        assert_eq!(sent.reports(), ["1;0", "1;33", "1;66", "1;100", "0;"]);
    }

    #[test]
    fn nothing_shows_without_a_total() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.finish_step(true);
        terminal.set_paused(true);
        terminal.refresh();
        drop(terminal);

        assert!(sent.bytes().is_empty());
    }

    #[test]
    fn steps_finished_before_the_total_count() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.finish_step(false);
        terminal.set_total(4);

        assert_eq!(sent.reports(), ["1;25"]);
    }

    #[test]
    fn a_failure_keeps_progress_in_the_error_state() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.set_total(4);
        terminal.finish_step(false);
        terminal.finish_step(true);
        terminal.finish_step(false);

        assert_eq!(sent.reports(), ["1;0", "1;25", "2;50", "2;75"]);
    }

    #[test]
    fn pausing_shows_the_paused_state_until_unpaused() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.set_total(4);
        terminal.finish_step(false);
        terminal.set_paused(true);
        terminal.set_paused(false);
        terminal.finish_step(true);
        terminal.set_paused(true);
        terminal.adjust_total(-2);
        terminal.set_paused(false);

        assert_eq!(
            sent.reports(),
            [
                "1;0", "1;25", "4;25", "1;25", "2;50", "4;50", "4;100", "2;100"
            ]
        );
    }

    #[test]
    fn adjust_total_changes_the_total() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.adjust_total(2);
        terminal.finish_step(false);
        terminal.adjust_total(2);
        terminal.adjust_total(-1);
        terminal.adjust_total(-10);

        assert_eq!(sent.reports(), ["1;0", "1;50", "1;25", "1;33", "1;100"]);
    }

    #[test]
    fn more_steps_than_the_total_stay_at_100() {
        let (mut terminal, sent) = TerminalProgress::recording();

        terminal.set_total(1);
        terminal.finish_step(false);
        terminal.finish_step(false);

        assert_eq!(sent.reports(), ["1;0", "1;100"]);
    }

    #[test]
    fn unchanged_progress_is_sent_again_after_refresh_interval() {
        let (mut terminal, sent) = TerminalProgress::recording();
        terminal.set_total(2);
        terminal.set_total(2);
        terminal.refresh();
        assert_eq!(sent.reports(), ["1;0"]);

        terminal.shown = Some((State::Normal(0), Instant::now() - REFRESH));
        terminal.refresh();
        terminal.refresh();

        assert_eq!(sent.reports(), ["1;0", "1;0"]);
    }

    #[test]
    fn a_terminal_without_progress_gets_nothing() {
        let mut terminal = TerminalProgress::new(None);

        terminal.set_total(2);
        terminal.finish_step(true);

        let mut command = Command::new("true");
        terminal.nest(&mut command);
        assert_eq!(command.get_envs().count(), 0);
    }

    #[test]
    fn progress_through_tmux_is_wrapped() {
        let (mut terminal, sent) = TerminalProgress::recording_through(Route::Tmux);

        terminal.set_total(2);
        drop(terminal);

        let mut expected = State::Normal(0).sequence(Route::Tmux);
        expected.extend_from_slice(CLEAR_THROUGH_TMUX);
        assert_eq!(sent.bytes(), expected);
    }

    #[test]
    fn nest_marks_commands_while_progress_shows() {
        let (mut terminal, _sent) = TerminalProgress::recording();
        let mut before = Command::new("true");
        terminal.nest(&mut before);
        assert_eq!(before.get_envs().count(), 0);

        terminal.set_total(2);
        let mut during = Command::new("true");
        terminal.nest(&mut during);

        let pid = std::process::id().to_string();
        let envs: Vec<_> = during.get_envs().collect();
        assert_eq!(envs, [(OWNER_ENV.as_ref(), Some(pid.as_ref()))], "{envs:?}");
    }

    const PID: u32 = 4242;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn route_recognizes_terminals_that_show_progress() {
        let terminals: [&[(&str, &str)]; 9] = [
            &[("TERM_PROGRAM", "ghostty")],
            &[("TERM", "xterm-ghostty")],
            &[("TERM_PROGRAM", "WezTerm")],
            &[("TERM_PROGRAM", "iTerm.app"), ("TERM_FEATURES", "MBT2ScP")],
            &[("TERM_FEATURES", "PMBT2Sc")],
            &[("WT_SESSION", "abc")],
            &[("ConEmuANSI", "ON")],
            &[("PTYXIS_VERSION", "48.1")],
            &[("KONSOLE_VERSION", "260400")],
        ];
        for vars in terminals {
            assert_eq!(route(env(vars), PID), Some(Route::Direct), "{vars:?}");
        }
    }

    #[test]
    fn route_skips_other_terminals() {
        let terminals: [&[(&str, &str)]; 6] = [
            &[],
            &[("TERM_PROGRAM", "Apple_Terminal")],
            &[("TERM_PROGRAM", "iTerm.app"), ("TERM_FEATURES", "MBT2Sc")],
            &[("TERM_FEATURES", "MBPx")],
            &[("PTYXIS_VERSION", "47.2")],
            &[("KONSOLE_VERSION", "251200")],
        ];
        for vars in terminals {
            assert_eq!(route(env(vars), PID), None, "{vars:?}");
        }
    }

    #[test]
    fn route_follows_the_setting() {
        let ghostty = ("TERM_PROGRAM", "ghostty");
        let unknown = ("TERM_PROGRAM", "Apple_Terminal");

        for off in ["0", "false", "off"] {
            assert_eq!(route(env(&[ghostty, (SETTING_ENV, off)]), PID), None);
        }
        for on in ["1", "true", "on"] {
            assert_eq!(
                route(env(&[unknown, (SETTING_ENV, on)]), PID),
                Some(Route::Direct)
            );
        }
        assert_eq!(
            route(env(&[ghostty, (SETTING_ENV, "auto")]), PID),
            Some(Route::Direct)
        );
    }

    #[test]
    fn route_skips_dumb_terminals() {
        let vars = [("TERM", "dumb"), ("WT_SESSION", "abc"), (SETTING_ENV, "1")];
        assert_eq!(route(env(&vars), PID), None);
    }

    #[test]
    fn route_leaves_progress_to_another_owner() {
        let ghostty = ("TERM_PROGRAM", "ghostty");

        assert_eq!(route(env(&[ghostty, (OWNER_ENV, "1")]), PID), None);
        assert_eq!(
            route(env(&[ghostty, (OWNER_ENV, "1"), (SETTING_ENV, "1")]), PID),
            None
        );
        assert_eq!(
            route(env(&[ghostty, (OWNER_ENV, "4242")]), PID),
            Some(Route::Direct)
        );
    }

    #[test]
    fn route_through_tmux() {
        let tmux = ("TMUX", "/tmp/tmux-501/default,1,0");
        let program = ("TERM_PROGRAM", "tmux");
        let old = ("TERM_PROGRAM_VERSION", "3.6a");

        for version in ["3.7", "3.7b", "4.0"] {
            let vars = [tmux, program, ("TERM_PROGRAM_VERSION", version)];
            assert_eq!(route(env(&vars), PID), Some(Route::Direct), "{version}");
        }
        for outer in [
            ("GHOSTTY_RESOURCES_DIR", "/Applications/Ghostty.app"),
            ("WEZTERM_EXECUTABLE", "/usr/bin/wezterm-gui"),
            ("TERM_FEATURES", "MBT2ScP"),
            ("WT_SESSION", "abc"),
            (SETTING_ENV, "1"),
        ] {
            let vars = [tmux, program, old, outer];
            assert_eq!(route(env(&vars), PID), Some(Route::Tmux), "{outer:?}");
        }
        assert_eq!(route(env(&[tmux, program, old]), PID), None);
        // tmux before 3.2 leaves TERM_PROGRAM alone.
        let vars = [tmux, ("TERM_PROGRAM", "ghostty")];
        assert_eq!(route(env(&vars), PID), Some(Route::Tmux));
    }

    #[test]
    fn has_feature_finds_whole_codes() {
        assert!(has_feature("MBT2ScP", "P"));
        assert!(has_feature("PMB", "P"));
        assert!(!has_feature("MBPx", "P"));
        assert!(!has_feature("MB T2P", "P"));
        assert!(!has_feature("", "P"));
    }

    #[test]
    fn tmux_versions() {
        for version in ["3.7", "3.7b", "3.10", "4.0"] {
            assert!(tmux_shows_progress(version), "{version}");
        }
        for version in ["3.6a", "3.6", "2.9", "next-3.7", "3", ""] {
            assert!(!tmux_shows_progress(version), "{version}");
        }
    }

    /// Set for a child process that runs one test's scenario.
    const CHILD_ENV: &str = "RETROGRESS_TEST_CHILD";

    fn in_child() -> bool {
        std::env::var_os(CHILD_ENV).is_some()
    }

    /// Runs this module's test `name` in a child process, which acts out
    /// its scenario because `CHILD_ENV` is set.
    fn run_in_child(name: &str, vars: &[(&str, &str)]) -> std::process::Output {
        let module = module_path!().split_once("::").unwrap().1;
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{name}")])
            .env_remove(OWNER_ENV)
            .env(CHILD_ENV, "1")
            .envs(vars.iter().copied())
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    mod signals {
        use super::*;
        use std::os::unix::process::ExitStatusExt;

        fn raise_sigint() {
            // SAFETY: raising a signal has no memory-safety requirements.
            unsafe { libc::raise(libc::SIGINT) };
        }

        #[test]
        fn ctrl_c_clears_progress() {
            if in_child() {
                let mut terminal = TerminalProgress::on_stderr(Some(Route::Direct));
                terminal.set_total(4);
                raise_sigint();
                unreachable!("SIGINT should have ended the process");
            }

            let output = run_in_child("signals::ctrl_c_clears_progress", &[]);

            assert_eq!(output.status.signal(), Some(libc::SIGINT), "{output:?}");
            assert_eq!(reports(&output.stderr), ["1;0", "0;"]);
        }

        static HANDLED: AtomicBool = AtomicBool::new(false);

        extern "C" fn record(_: libc::c_int) {
            HANDLED.store(true, Ordering::SeqCst);
        }

        #[test]
        fn ctrl_c_goes_on_to_the_previous_handler() {
            if in_child() {
                // SAFETY: `record` only stores to an atomic.
                unsafe {
                    libc::signal(
                        libc::SIGINT,
                        record as extern "C" fn(libc::c_int) as libc::sighandler_t,
                    )
                };
                let mut terminal = TerminalProgress::on_stderr(Some(Route::Direct));
                terminal.set_total(4);
                raise_sigint();
                assert!(HANDLED.load(Ordering::SeqCst));
                terminal.finish_step(false);
                return;
            }

            let output = run_in_child("signals::ctrl_c_goes_on_to_the_previous_handler", &[]);

            assert!(output.status.success(), "{output:?}");
            assert_eq!(reports(&output.stderr), ["1;0", "0;", "1;25", "0;"]);
        }

        #[test]
        fn ignored_ctrl_c_stays_ignored() {
            if in_child() {
                // SAFETY: ignoring a signal has no memory-safety requirements.
                unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
                let mut terminal = TerminalProgress::on_stderr(Some(Route::Direct));
                terminal.set_total(4);
                raise_sigint();
                return;
            }

            let output = run_in_child("signals::ignored_ctrl_c_stays_ignored", &[]);

            assert!(output.status.success(), "{output:?}");
            assert_eq!(reports(&output.stderr), ["1;0", "0;"]);
        }
    }

    #[test]
    fn panic_clears_progress_for_good() {
        if in_child() {
            let mut terminal = TerminalProgress::on_stderr(Some(Route::Direct));
            terminal.set_total(4);
            let _ = std::panic::catch_unwind(|| panic!("boom"));
            terminal.finish_step(false);
            terminal.shown = Some((State::Normal(25), Instant::now() - REFRESH));
            terminal.refresh();
            return;
        }

        let output = run_in_child("panic_clears_progress_for_good", &[]);

        assert!(output.status.success(), "{output:?}");
        assert_eq!(reports(&output.stderr), ["1;0", "0;"]);
    }

    #[test]
    fn claim_makes_this_process_the_owner() {
        if in_child() {
            // SAFETY: the child process runs this test alone.
            unsafe { claim_terminal_progress() };
            let pid = std::process::id().to_string();
            assert_eq!(std::env::var(OWNER_ENV).unwrap(), pid);
            return;
        }

        let output = run_in_child("claim_makes_this_process_the_owner", &[]);

        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn claim_keeps_another_owner() {
        if in_child() {
            // SAFETY: the child process runs this test alone.
            unsafe { claim_terminal_progress() };
            assert_eq!(std::env::var(OWNER_ENV).unwrap(), "1");
            return;
        }

        let output = run_in_child("claim_keeps_another_owner", &[(OWNER_ENV, "1")]);

        assert!(output.status.success(), "{output:?}");
    }
}
