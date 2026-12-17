# Change log

## Unreleased

## 3.2.0

- Show the terminal's paused `OSC 9;4` state while `ProgressBar::prompt`
  waits for input.

## 3.1.0

- Add `ProgressBar::set_total` and `ProgressBar::adjust_total` to show
  overall progress in the terminal with `OSC 9;4`. Each succeeded or
  failed bar counts as a step, and a failure shows the terminal's error
  state right away.
- Only send `OSC 9;4` when stderr is a terminal that shows it, wrap it
  for passthrough inside tmux before 3.7, and turn it off with
  `RETROGRESS_TERM_PROGRESS=0`.
- Clear the terminal's progress when the last `ProgressBar` clone drops,
  on panic, and on Ctrl-C.
- Add `ProgressBar::nest` and `claim_terminal_progress` to keep nested
  retrogress processes from overwriting the terminal's progress.

## 3.0.0

- Add `Parallel::failure_output` to print all of a failed bar's output
  (`FailureOutput::Full`) or its last lines (`FailureOutput::Limit`), at
  full width.
- Truncate a failed Parallel bar's output lines to the terminal width,
  like a running bar's.
- Split Parallel output into lines and show bar messages on one line, so
  newlines no longer break the redraw.
- Re-read the terminal size from stderr on every Parallel render, so
  resizes take effect.
- Drop a `ProgressBar` without waiting up to 80ms for its next tick.
- Stop leaking a `ProgressBar`'s clone counter, and remove its `unsafe`
  `Send` and `Sync` impls.
- Redraw the running Sync bar after output for another bar clears its
  line.
- Don't print a blank line when a hidden Sync bar finishes.
- Only end the line after a Sync redraw when the bar is no longer
  current.
- Stop Sync bars from redrawing over an active prompt.
- Don't clear current bar when a stale Sync bar finishes.

### Breaking changes

- Using an unknown or finished bar ref now panics in the caller. Sync no
  longer reprints finished bars, and Parallel no longer crashes its
  worker thread and stops all output.

## 2.0.0

### Breaking changes

- `prompt` returns `Result<String, retrogress::Error>` instead of
  `String`.
- Handle Ctrl+C that may reach prompts.

## 1.5.0

- Handle Ctrl+U and Alt+Backspace in inputs.
- Use edition 2024.

## 1.4.0

- Add simple back buffer for reducing size of parallel renders.
- Implement stdlib traits on structs, enums for general usability:
  - Display on ProgressMessage.
  - Debug, From dyn Progress on ProgressBar.
  - Clone, Copy, Debug, Display on parallel Status.
  - Debug on Sync, Renderer, Parallel.

## 1.3.0

- Truncate progress output to terminal width.

## 1.2.0

- Proactively release locks prior to IO.

## 1.1.0

- Add required `print_inline` to `Progress` trait.

## 1.0.0

- Add required `prompt`, `clear_prompt`, and `set_prompt_input` to
  `Progress` trait.
- Introduce `retrogress::Parallel` progress bar.
- Remove dependency on indicatif.

## 0.2.1

- Always enable ansi colors.
- Disable tick when hidden.

## 0.2.0

- add `hide` and `show` to `Progress`.

## 0.1.0

- `retrogress::Sync` for cases when a single progres bar is running at
  one time.
- `retrogress::ProgressBar` to wrap `Box<dyn Progress>`.
