# Retrogress

Retrogress provides thread-safe progress bars with a simple and limited
API that can be passed between modules and functions.

This crate is designed for projects that need to share progress bars
between different sections of code. It provides implementations for both
single-threaded (Sync) and multi-threaded (Parallel) scenarios, allowing
progress bars to be passed around, borrowed, or moved between threads.

## Usage

``` rust
use retrogress::{ProgressBar, Sync};

let mut progress = ProgressBar::new(Sync::boxed());
let pb = progress.append("step 1");
progress.println(pb, "Write a line of text above the progress bar");
progress.succeeded(pb);
```

Use `Parallel` to run multible bars concurrently. A running bar shows
its latest 5 lines, cut to the terminal width. A failed bar prints its
latest 5 lines above the remaining bars, also cut to width. To print
more:

``` rust
use retrogress::{FailureOutput, Parallel, ProgressBar};

// Every line the bar printed, at full width.
let parallel = Parallel::new().failure_output(FailureOutput::Full);

// Or only its last 50 lines, at full width.
let parallel =
    Parallel::new().failure_output(FailureOutput::Limit { max_lines: 50 });

let mut progress = ProgressBar::new(Box::new(parallel));
```

## Terminal progress

`set_total` shows overall progress in the terminal's tab, title bar or
taskbar. Each bar that succeeds or fails counts as a step. After a
failure, the terminal shows its error state.

``` rust
use retrogress::{ProgressBar, Sync};

let mut progress = ProgressBar::new(Sync::boxed());
progress.set_total(3);

let pb = progress.append("step 1");
progress.succeeded(pb); // 33%

// Two more steps turned up.
progress.adjust_total(2); // 20%
```

Retrogress sends `OSC 9;4` to stderr when it's a terminal that shows it:
Ghostty, iTerm2 3.6.6 and later, WezTerm, Windows Terminal, ConEmu,
Konsole 26.04 and later, Ptyxis 48 and later, and tmux 3.7 and later.
Inside older tmux, it wraps the sequence for passthrough, which needs
`set -g allow-passthrough on`. The terminal's progress clears when the
last `ProgressBar` clone drops, on panic, and on Ctrl-C (on Unix).

Set `RETROGRESS_TERM_PROGRESS=0` to turn it off, or
`RETROGRESS_TERM_PROGRESS=1` to turn it on in a terminal retrogress
doesn't recognize.

A retrogress process started by another one would overwrite its
progress. To leave the progress to the parent, mark the commands it
starts:

``` rust
let status = progress.nest(Command::new("medic").arg("audit")).status();
```

Or claim the progress for the whole process at the start of `main`,
before starting any threads:

``` rust
// SAFETY: no other threads are running yet.
unsafe { retrogress::claim_terminal_progress() };
```

## Examples

``` bash
cargo run --example sync
cargo run --example parallel
```
