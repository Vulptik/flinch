//! Minimum display times for the installing screen's stages. Burn runs at full speed; the
//! screen trails it so a fast install, update, repair or uninstall still reads as checking,
//! installing Flinch and finishing. Slow work shows as it happens, and failures, cancellation and
//! quiet runs are never held.
use crate::{Phase, STAGE_FILES, State};

/// Checking shows at least this long.
pub const CHECKING_MS: u64 = 800;
/// Install Flinch (copying, then registering) shows at least this long while its bar fills.
pub const APP_MS: u64 = 2000;
/// Finishing shows at least this long before Done or the result.
pub const FINISHING_MS: u64 = 600;

const CHECKING: usize = 0;
const APP: usize = 1;
const FINISHING: usize = 2;
/// The engine finished the operation: past every stage.
const COMPLETE: usize = 3;

#[derive(Clone, Copy, Debug)]
struct Run {
  operation: i32,
  started: u64,
  /// The stage on screen and when it appeared.
  stage: usize,
  since: u64,
  /// The bar on screen, and where it stood when Install Flinch appeared.
  bar: i32,
  from: i32,
  /// The permission card covered the stages on the last view.
  covered: bool,
}

/// `from` rising linearly to 100 over `span` ms; 100 only once `elapsed` reaches `span`.
fn ramp(from: i32, elapsed: u64, span: u64) -> i32 {
  let from = from.clamp(0, 100);
  let rise = (100 - from) as u64 * elapsed.min(span) / span.max(1);
  from + rise as i32
}

/// The installing screen's view of the engine state, driven by a millisecond clock.
#[derive(Debug, Default)]
pub struct Pacing {
  run: Option<Run>,
  behind: bool,
}

impl Pacing {
  /// The state to show at `now_ms` for the engine state `real`. With `smooth` the bar fills
  /// gradually; without it (reduced motion) the bar shows the engine's progress and only the
  /// stage minimums apply.
  pub fn view(&mut self, real: &State, now_ms: u64, smooth: bool) -> State {
    self.behind = false;
    let busy = matches!(real.phase, Phase::Planning | Phase::Applying);
    // Only a shown install, update, repair or uninstall is paced. Quiet runs, the Done screen's
    // shortcuts, failures and cancellation show as they are.
    let paced = real.display
      && !real.canceling
      && matches!(real.operation, 4 | 6 | 8)
      && (busy || real.phase == Phase::Complete);
    if !paced {
      self.run = None;
      return real.clone();
    }
    match self.run {
      Some(run) if run.operation == real.operation => {},
      _ if busy => {
        self.run = Some(Run {
          operation: real.operation,
          started: now_ms,
          stage: CHECKING,
          since: now_ms,
          bar: 0,
          from: 0,
          covered: false,
        });
      },
      // Finished without a paced run to complete: nothing to hold.
      _ => {
        self.run = None;
        return real.clone();
      },
    }
    let Some(run) = self.run.as_mut() else {
      return real.clone();
    };
    if run.stage == CHECKING && (real.awaiting_permission || run.covered) {
      // The permission card covers the stages: checking's minimum and the bar's pace start once
      // it is gone, so a slow approval cannot let cache progress jump the bar.
      run.since = now_ms;
      let span = CHECKING_MS + APP_MS;
      run.started = now_ms.saturating_sub(run.bar.clamp(0, 100) as u64 * span / 100);
    }
    run.covered = real.awaiting_permission;
    let (target, target_bar) = match real.phase {
      Phase::Complete => (COMPLETE, 100),
      Phase::Applying if real.stage != 0 && real.progress >= 100 => (FINISHING, 100),
      Phase::Applying if real.stage != 0 => (APP, real.progress.clamp(0, 100)),
      _ => (CHECKING, real.progress.clamp(0, 100)),
    };
    if run.stage == CHECKING && target > CHECKING && now_ms.saturating_sub(run.since) >= CHECKING_MS
    {
      run.stage = APP;
      run.since = now_ms;
      run.from = run.bar;
    }
    // The bar never runs ahead of the engine. Paced, it fills at most at the pace that takes
    // checking and Install Flinch together to 100 %, and from wherever it stands when Install
    // Flinch appears, it reaches 100 % no sooner than that stage's minimum.
    let cap = if !smooth {
      100
    } else {
      match run.stage {
        CHECKING => ramp(0, now_ms.saturating_sub(run.started), CHECKING_MS + APP_MS),
        APP => ramp(run.from, now_ms.saturating_sub(run.since), APP_MS),
        _ => 100,
      }
    };
    run.bar = run.bar.max(target_bar.min(cap));
    if run.stage == APP && run.bar >= 100 && now_ms.saturating_sub(run.since) >= APP_MS {
      run.stage = FINISHING;
      run.since = now_ms;
    }
    if run.stage == FINISHING
      && target == COMPLETE
      && now_ms.saturating_sub(run.since) >= FINISHING_MS
    {
      self.run = None;
      return real.clone();
    }
    self.behind = run.stage < target || run.bar < target_bar;
    let mut shown = real.clone();
    shown.phase = if run.stage == CHECKING && real.phase == Phase::Planning {
      Phase::Planning
    } else {
      Phase::Applying
    };
    shown.stage = match run.stage {
      CHECKING => 0,
      _ if real.stage != 0 => real.stage,
      _ => STAGE_FILES,
    };
    // A full bar reads as finishing; the stages before it keep it short of full.
    shown.progress = if run.stage < FINISHING {
      run.bar.min(99)
    } else {
      run.bar
    };
    shown
  }

  /// The screen trails the engine and must be shown again as time passes.
  pub fn pending(&self) -> bool {
    self.behind
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{STAGE_REGISTERING, Screen};

  const TICK: u64 = 16;

  /// An operation the engine runs on its own schedule: `at(ms)` gives its state at that time.
  fn engine(operation: i32) -> State {
    State {
      phase: Phase::Planning,
      operation,
      display: true,
      installed: operation != 6,
      ..Default::default()
    }
  }

  fn at(operation: i32, ms: u64, checking: u64, files: u64, done: u64, complete: u64) -> State {
    let mut state = engine(operation);
    if ms >= checking {
      state.phase = Phase::Applying;
    }
    if ms >= files {
      state.stage = STAGE_FILES;
      let span = done.saturating_sub(files).max(1);
      state.progress = (100 * (ms - files).min(span) / span) as i32;
    }
    if ms >= done.saturating_sub((done - files) / 4) {
      state.stage = STAGE_REGISTERING;
    }
    if ms >= complete {
      state
        .apply_event(5, 0, 0)
        .expect("the engine reports success");
    }
    state
  }

  /// Ticks a paced run every frame and returns the shown states with their times.
  fn play(
    pacing: &mut Pacing,
    smooth: bool,
    until: u64,
    real: impl Fn(u64) -> State,
  ) -> Vec<(u64, State, State)> {
    (0..=until / TICK)
      .map(|frame| {
        let now = frame * TICK;
        let real = real(now);
        let shown = pacing.view(&real, now, smooth);
        (now, real, shown)
      })
      .collect()
  }

  fn stage_of(state: &State) -> usize {
    if state.phase == Phase::Complete {
      COMPLETE
    } else {
      state.progress().current
    }
  }

  #[test]
  fn fast_runs_keep_every_stage_up_long_enough_and_end_full() {
    for smooth in [true, false] {
      for operation in [4, 6, 8] {
        let mut pacing = Pacing::default();
        let frames = play(&mut pacing, smooth, 6000, |ms| {
          at(operation, ms, 5, 10, 40, 50)
        });
        let mut starts = [None; 4];
        let mut previous = (0, 0);
        for (now, real, shown) in &frames {
          let stage = stage_of(shown);
          starts[stage].get_or_insert(*now);
          assert!(stage >= previous.0, "stages never go back");
          assert!(shown.progress >= previous.1, "the bar never goes back");
          assert!(
            shown.progress <= real.progress,
            "the bar never leads the engine"
          );
          if smooth {
            assert!(
              shown.progress - previous.1 <= 2,
              "the bar fills without jumps"
            );
          }
          if stage == APP {
            assert!(shown.progress < 100, "a full bar would read as finishing");
          }
          if stage < COMPLETE {
            let expected = if operation == 6 {
              Screen::Installing
            } else {
              Screen::Progress
            };
            assert_eq!(shown.screen(), Some(expected));
          } else {
            assert_eq!(shown.screen(), real.screen());
          }
          previous = (stage, shown.progress);
        }
        let [Some(checking), Some(app), Some(finishing), Some(complete)] = starts else {
          panic!("every stage shows: {starts:?}");
        };
        assert_eq!(checking, 0);
        assert!(app - checking >= CHECKING_MS);
        assert!(finishing - app >= APP_MS);
        assert!(complete - finishing >= FINISHING_MS);
        // Held only until the last minimum ends, by at most one frame.
        assert!(complete - finishing < FINISHING_MS + TICK);
        let last_held = frames
          .iter()
          .rev()
          .find(|(_, _, shown)| shown.phase != Phase::Complete)
          .expect("a held frame");
        assert_eq!(
          last_held.2.progress, 100,
          "the bar shows full before the result"
        );
        assert!(!pacing.pending(), "a released run stops the frame timer");
        let fresh = operation == 6;
        assert_eq!(
          frames.last().map(|(_, _, shown)| shown.screen()),
          Some(Some(if fresh { Screen::Done } else { Screen::Result }))
        );
      }
    }
  }

  #[test]
  fn slow_runs_show_exactly_what_the_engine_reports() {
    for smooth in [true, false] {
      let mut pacing = Pacing::default();
      let frames = play(&mut pacing, smooth, 11_000, |ms| {
        at(6, ms, 1000, 1500, 9000, 9800)
      });
      for (now, real, shown) in &frames {
        assert_eq!(shown.screen(), real.screen(), "screen at {now} ms");
        assert_eq!(shown.progress(), real.progress(), "stage at {now} ms");
        assert_eq!(shown.progress, real.progress, "bar at {now} ms");
        assert!(!pacing.pending(), "no frame timer at {now} ms");
      }
      let done = frames
        .iter()
        .find(|(_, _, shown)| shown.phase == Phase::Complete)
        .map(|(now, _, _)| *now);
      assert_eq!(
        done,
        Some(9808),
        "the result shows on the first frame after completion"
      );
    }
  }

  #[test]
  fn failures_and_cancellation_show_at_once() {
    let mut pacing = Pacing::default();
    let running = |ms| at(6, ms, 5, 10, 40, u64::MAX);
    play(&mut pacing, true, 400, running);
    assert!(pacing.pending());
    let mut failed = running(416);
    failed
      .apply_event(6, 0x8007_0643_u32 as i32, 0)
      .expect("failure");
    let shown = pacing.view(&failed, 416, true);
    assert_eq!(shown.screen(), Some(Screen::Failed));
    assert!(!pacing.pending());

    let mut pacing = Pacing::default();
    play(&mut pacing, true, 400, running);
    let mut cancelling = running(416);
    cancelling.canceling = true;
    assert_eq!(
      pacing.view(&cancelling, 416, true).screen(),
      Some(Screen::Cancelling)
    );
    let mut cancelled = cancelling.clone();
    cancelled
      .apply_event(5, crate::USER_EXIT, 0)
      .expect("rolled back");
    assert_eq!(
      pacing.view(&cancelled, 432, true).screen(),
      Some(Screen::Cancelled)
    );
    // A cancel that came too late to stop the engine: its success shows at once, not paced again.
    let mut late = cancelling;
    late.apply_event(5, 0, 0).expect("completed anyway");
    let mut pacing = Pacing::default();
    play(&mut pacing, true, 400, running);
    let mut stopping = running(416);
    stopping.canceling = true;
    pacing.view(&stopping, 416, true);
    assert_eq!(pacing.view(&late, 432, true).screen(), Some(Screen::Done));
  }

  #[test]
  fn progress_never_goes_back() {
    for smooth in [true, false] {
      let mut pacing = Pacing::default();
      let mut highest = 0;
      for (frame, progress) in [0, 20, 60, 30, 10, 70, 50, 90, 40, 99].iter().enumerate() {
        for step in 0..40 {
          let now = (frame as u64 * 40 + step) * TICK;
          let real = State {
            phase: Phase::Applying,
            stage: STAGE_FILES,
            progress: *progress,
            ..engine(8)
          };
          let shown = pacing.view(&real, now, smooth);
          assert!(
            shown.progress >= highest,
            "{} after {highest}",
            shown.progress
          );
          highest = shown.progress;
        }
      }
    }
  }

  #[test]
  fn quiet_runs_and_shortcuts_are_never_held() {
    let mut pacing = Pacing::default();
    let frames = play(&mut pacing, true, 1000, |ms| State {
      display: false,
      ..at(6, ms, 5, 10, 40, 50)
    });
    for (now, real, shown) in &frames {
      assert_eq!(shown.screen(), real.screen(), "quiet screen at {now} ms");
      assert_eq!(shown.progress, real.progress);
      assert!(!pacing.pending());
    }
    let mut pacing = Pacing::default();
    let mut shortcuts = State {
      phase: Phase::Applying,
      stage: STAGE_FILES,
      progress: 40,
      ..engine(7)
    };
    assert_eq!(pacing.view(&shortcuts, 0, true).progress, 40);
    shortcuts.apply_event(5, 0, 0).expect("shortcuts applied");
    assert_eq!(pacing.view(&shortcuts, 16, true).phase, Phase::Complete);
    assert!(!pacing.pending());
  }

  #[test]
  fn a_permission_wait_neither_fills_the_bar_nor_counts_as_checking() {
    let mut pacing = Pacing::default();
    let frames = play(&mut pacing, true, 8000, |ms| {
      let mut state = at(6, ms, 5, 3100, 3150, 3200);
      if ms < 3000 {
        state.awaiting_permission = true;
      } else if ms < 3100 {
        // Burn's cache progress arrives at once after the approval.
        state.progress = 50;
      }
      state
    });
    let mut previous = 0;
    let mut app = None;
    for (now, _, shown) in &frames {
      assert!(shown.progress - previous <= 2, "the bar jumped at {now} ms");
      previous = shown.progress;
      if stage_of(shown) == APP {
        app.get_or_insert(*now);
      }
    }
    let app = app.expect("Install Flinch shows");
    assert!(
      app >= 3000 + CHECKING_MS,
      "checking counted under the card: {app} ms"
    );
    assert_eq!(
      frames.last().map(|(_, _, shown)| shown.phase),
      Some(Phase::Complete)
    );
  }

  #[test]
  fn retry_paces_again_from_checking() {
    let mut pacing = Pacing::default();
    let running = |ms| at(8, ms, 5, 10, 40, u64::MAX);
    play(&mut pacing, true, 1200, running);
    let mut failed = running(1216);
    failed.apply_event(6, -1, 0).expect("failure");
    pacing.view(&failed, 1216, true);
    let retried = at(8, 0, 5, 10, 40, 50);
    let shown = pacing.view(&retried, 1232, true);
    assert_eq!(shown.progress().current, CHECKING);
    assert_eq!(shown.progress, 0);
    let later = at(8, 100, 5, 10, 40, 50);
    assert_eq!(pacing.view(&later, 1332, true).progress().current, CHECKING);
  }
}
