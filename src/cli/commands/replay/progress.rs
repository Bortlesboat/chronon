//! Terminal progress display for profile replay.

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

pub(super) fn new_replay_progress_bar(total: u64) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    if let Ok(style) = ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
    {
        pb.set_style(style.progress_chars("\u{2588}\u{2592}\u{2591}"));
    }
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}
