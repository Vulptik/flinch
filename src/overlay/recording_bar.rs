//! The recording toolbar shared by every platform: its state while a video records, sizes,
//! layout, hit regions and status text, and its painting over a small canvas that each platform
//! provides (Direct2D on Windows in `recording_toolbar.rs`, Skia on Linux).

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::overlay::palette;
use crate::overlay::text_style::TextStyle;
#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;
#[cfg(windows)]
use windows::Win32::Foundation::RECT;

pub(crate) const TIMER_RIGHT_PADDING: i32 = 16;

pub(crate) const TIMER_TEXT_STYLE: TextStyle = TextStyle {
  size: 14.0,
  semibold: false,
  leading: false,
};

pub fn recording_pulse_alpha(phase: RecordingPhase, age: Duration) -> u8 {
  if phase != RecordingPhase::Recording {
    return 32;
  }
  let cycle = (age.as_millis() % 2800) as f64 / 2800.0;
  (38.0 - 16.0 * (cycle * std::f64::consts::TAU).cos()).round() as u8
}

pub(crate) fn status_text_style(phase: RecordingPhase) -> TextStyle {
  if matches!(phase, RecordingPhase::Recording | RecordingPhase::Paused) {
    TIMER_TEXT_STYLE
  } else {
    TextStyle::LABEL
  }
}

pub const TOOLBAR_W: i32 = 428;
pub const TOOLBAR_H: i32 = 38;
pub const TIMER_SECTION_W: i32 = 238;
pub const PAUSE_SECTION_W: i32 = 112;
pub const STOP_SECTION_W: i32 = 78;
pub const BTN_TOP_OFFSET: i32 = 4;
pub const BTN_H: i32 = 30;
/// Concentric with the panel's corner, since the buttons sit BTN_TOP_OFFSET inside it.
pub const BTN_RADIUS: i32 = 10;
pub const TOOLBAR_GAP: i32 = 6;
#[cfg(windows)]
pub const TOOLBAR_MARGIN: i32 = 4;

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum HoverTarget {
  None,
  Drag,
  Microphone,
  Pause,
  Stop,
}

/// The microphone button's section: an icon-only square beside Pause.
pub const MICROPHONE_SECTION_W: i32 = 40;
pub use crate::video::controller::MicrophoneState;

#[derive(Clone, Copy)]
pub struct PauseState {
  pub is_paused: bool,
  pub total_paused: Duration,
  pub pause_started_at: Option<Instant>,
}

impl Default for PauseState {
  fn default() -> Self {
    Self {
      is_paused: false,
      total_paused: Duration::ZERO,
      pause_started_at: None,
    }
  }
}

impl PauseState {
  pub fn set_paused(&mut self, paused: bool, now: Instant) -> bool {
    if self.is_paused == paused {
      return false;
    }

    self.is_paused = paused;
    if paused {
      self.pause_started_at = Some(now);
    } else if let Some(started) = self.pause_started_at.take() {
      self.total_paused += now.saturating_duration_since(started);
    }

    true
  }

  pub fn sync_from_flag(&mut self, paused: bool, now: Instant) -> bool {
    self.set_paused(paused, now)
  }

  pub fn elapsed_since(&self, start_time: Instant, now: Instant) -> Duration {
    let current_pause = if self.is_paused {
      self
        .pause_started_at
        .map(|started| now.saturating_duration_since(started))
        .unwrap_or_default()
    } else {
      Duration::ZERO
    };

    now
      .saturating_duration_since(start_time)
      .saturating_sub(self.total_paused + current_pause)
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TimerTextStyle {
  Hms,
  #[cfg(windows)]
  Gif {
    limit_secs: u32,
  },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingPhase {
  Starting,
  Recording,
  Paused,
  Pausing,
  Resuming,
}

impl RecordingPhase {
  pub fn can_pause(self) -> bool {
    matches!(self, Self::Recording | Self::Paused)
  }
}

#[derive(Clone, Copy)]
pub struct ToolbarMetrics {
  pub width: i32,
  pub height: i32,
  pub timer_width: i32,
  pub pause_width: i32,
  pub stop_width: i32,
  /// The microphone button's section; 0 when the recording has no microphone.
  pub microphone_width: i32,
  pub button_top: i32,
  pub button_height: i32,
  pub button_radius: i32,
  pub divider_top_inset: i32,
  pub divider_bottom_inset: i32,
  pub dot_offset_x: i32,
  pub timer_text_offset_x: i32,
}

pub const TOOLBAR_METRICS: ToolbarMetrics = ToolbarMetrics {
  width: TOOLBAR_W,
  height: TOOLBAR_H,
  timer_width: TIMER_SECTION_W,
  pause_width: PAUSE_SECTION_W,
  stop_width: STOP_SECTION_W,
  microphone_width: 0,
  button_top: BTN_TOP_OFFSET,
  button_height: BTN_H,
  button_radius: BTN_RADIUS,
  divider_top_inset: 7,
  divider_bottom_inset: 7,
  dot_offset_x: 32,
  timer_text_offset_x: 48,
};

/// Measure the active copy, keeping action widths stable across Pause/Resume.
/// Changes to status width extend to the left so action targets stay in place.
pub fn fitted_metrics(
  renderer: &mut impl MeasureText,
  lang: &str,
  phase: RecordingPhase,
  elapsed: Duration,
  style: TimerTextStyle,
) -> anyhow::Result<ToolbarMetrics> {
  let measure = |renderer: &mut dyn MeasureText, text: &str| -> anyhow::Result<i32> {
    Ok(renderer.measure_text(text, TextStyle::LABEL)?.ceil() as i32)
  };
  let labels = crate::i18n::recording_controls(lang);
  let pause_width = measure(renderer, labels.pause)?.max(measure(renderer, labels.resume)?) + 48;
  let stop_width = measure(renderer, labels.stop)? + 38;
  let sample_secs = if elapsed.as_secs() < 3600 {
    3599
  } else {
    elapsed.as_secs().max(359999)
  };
  let sample = Duration::from_secs(sample_secs);
  let mut text_width = renderer
    .measure_text(
      &recording_status_text(lang, phase, elapsed, style)?,
      status_text_style(phase),
    )?
    .ceil() as i32;
  for state in [RecordingPhase::Recording, RecordingPhase::Paused] {
    text_width = text_width.max(
      renderer
        .measure_text(
          &recording_status_text(lang, state, sample, style)?,
          status_text_style(state),
        )?
        .ceil() as i32,
    );
  }
  let timer_width = 56 + text_width + TIMER_RIGHT_PADDING;
  Ok(ToolbarMetrics {
    width: timer_width + pause_width + stop_width,
    timer_width,
    pause_width,
    stop_width,
    dot_offset_x: 40,
    timer_text_offset_x: 56,
    ..TOOLBAR_METRICS
  })
}

/// The same metrics with the microphone button's section added (or removed).
pub fn with_microphone(metrics: ToolbarMetrics, microphone: bool) -> ToolbarMetrics {
  let width = if microphone { MICROPHONE_SECTION_W } else { 0 };
  ToolbarMetrics {
    width: metrics.width - metrics.microphone_width + width,
    microphone_width: width,
    ..metrics
  }
}

#[derive(Clone, Copy)]
pub struct ToolbarLayout {
  pub background_rect: RECT,
  pub drag_rect: RECT,
  /// The microphone button, when the recording has one.
  pub microphone_rect: Option<RECT>,
  pub pause_rect: RECT,
  pub stop_rect: RECT,
  pub timer_rect: RECT,
  pub divider_x: i32,
  pub dot_x: i32,
  pub dot_y: i32,
}

pub fn toolbar_layout(metrics: ToolbarMetrics, origin_x: i32, origin_y: i32) -> ToolbarLayout {
  let background_rect = RECT {
    left: origin_x,
    top: origin_y,
    right: origin_x + metrics.width,
    bottom: origin_y + metrics.height,
  };
  let actions = origin_x + metrics.timer_width + metrics.microphone_width;
  let microphone_rect = (metrics.microphone_width > 0).then(|| RECT {
    left: origin_x + metrics.timer_width + 4,
    top: origin_y + metrics.button_top,
    right: actions - 2,
    bottom: origin_y + metrics.button_top + metrics.button_height,
  });
  let pause_rect = RECT {
    left: actions + 4,
    top: origin_y + metrics.button_top,
    right: actions + metrics.pause_width - 4,
    bottom: origin_y + metrics.button_top + metrics.button_height,
  };
  let stop_rect = RECT {
    left: actions + metrics.pause_width + 4,
    top: origin_y + metrics.button_top,
    right: actions + metrics.pause_width + metrics.stop_width - 4,
    bottom: origin_y + metrics.button_top + metrics.button_height,
  };
  let timer_rect = RECT {
    left: origin_x + metrics.timer_text_offset_x,
    top: origin_y,
    right: origin_x + metrics.timer_width - TIMER_RIGHT_PADDING,
    bottom: origin_y + metrics.height,
  };

  ToolbarLayout {
    background_rect,
    drag_rect: RECT {
      right: origin_x + 32,
      ..background_rect
    },
    microphone_rect,
    pause_rect,
    stop_rect,
    timer_rect,
    divider_x: origin_x + metrics.timer_width,
    dot_x: origin_x + metrics.dot_offset_x,
    dot_y: origin_y + (metrics.height - 8) / 2,
  }
}

pub fn point_in_rect(x: i32, y: i32, rect: RECT) -> bool {
  x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

pub fn hover_from_point(x: i32, y: i32, pause_rect: RECT, stop_rect: RECT) -> HoverTarget {
  if point_in_rect(x, y, pause_rect) {
    HoverTarget::Pause
  } else if point_in_rect(x, y, stop_rect) {
    HoverTarget::Stop
  } else {
    HoverTarget::None
  }
}

pub fn toolbar_hover(x: i32, y: i32, layout: ToolbarLayout) -> HoverTarget {
  if point_in_rect(x, y, layout.drag_rect) {
    HoverTarget::Drag
  } else if layout
    .microphone_rect
    .is_some_and(|rect| point_in_rect(x, y, rect))
  {
    HoverTarget::Microphone
  } else {
    hover_from_point(x, y, layout.pause_rect, layout.stop_rect)
  }
}

pub struct ToolbarAnimation {
  pub opacity: u8,
  /// Drag, Pause, Stop and Microphone hover alphas.
  pub hover: [u8; 4],
  pub dot_color: [u8; 3],
  /// The microphone button's state; `None` draws no button.
  pub microphone: Option<MicrophoneState>,
}

pub fn status_dot_color(phase: RecordingPhase) -> [u8; 3] {
  match phase {
    RecordingPhase::Recording => palette::ACTIVE_ICON,
    RecordingPhase::Paused | RecordingPhase::Pausing => [245, 184, 76],
    RecordingPhase::Starting | RecordingPhase::Resuming => palette::SECONDARY_TEXT,
  }
}

/// The toolbar's icons, as each platform draws them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarIcon {
  Grip,
  Microphone,
  MicrophoneMuted,
  Pause,
  Resume,
  Stop,
}

/// Measures a label as the platform's text renderer lays it out.
pub trait MeasureText {
  fn measure_text(&mut self, label: &str, style: TextStyle) -> Result<f32>;
}

/// What the toolbar paints with, in physical pixels at the toolbar's own scale. Text is centered
/// vertically in its rect, on one line, trimmed with an ellipsis.
pub trait ToolbarCanvas: MeasureText {
  /// The raised panel behind the controls.
  fn panel(&mut self, rect: RECT) -> Result<()>;
  fn rounded(&mut self, rect: RECT, radius: f32, color: [u8; 3], alpha: u8) -> Result<()>;
  fn fill(&mut self, rect: RECT, color: [u8; 3]) -> Result<()>;
  /// `icon` at its design size, centered in `rect`.
  fn icon(&mut self, rect: RECT, icon: ToolbarIcon, color: [u8; 3]) -> Result<()>;
  fn text(&mut self, rect: RECT, label: &str, style: TextStyle, color: [u8; 3]) -> Result<()>;
}

/// Paints the toolbar onto `canvas`.
#[allow(clippy::too_many_arguments)]
pub fn paint_toolbar(
  canvas: &mut impl ToolbarCanvas,
  layout: ToolbarLayout,
  metrics: ToolbarMetrics,
  hover: HoverTarget,
  is_paused: bool,
  elapsed: Duration,
  timer_style: TimerTextStyle,
  lang: &str,
  phase: RecordingPhase,
  pulse_alpha: u8,
  pressed: HoverTarget,
  animation: &ToolbarAnimation,
) -> Result<()> {
  canvas.panel(layout.background_rect)?;
  if animation.hover[0] > 0 {
    canvas.rounded(
      RECT {
        left: layout.drag_rect.left + 4,
        right: layout.drag_rect.right - 2,
        top: layout.drag_rect.top + metrics.button_top,
        bottom: layout.drag_rect.bottom - metrics.button_top,
      },
      metrics.button_radius as f32,
      palette::HOVER,
      animation.hover[0],
    )?;
  }
  // The drag handle shares the screenshot toolbar's icon, centered where its dots sat.
  canvas.icon(
    RECT {
      left: layout.background_rect.left + 7,
      right: layout.background_rect.left + 27,
      ..layout.background_rect
    },
    ToolbarIcon::Grip,
    palette::MUTED,
  )?;
  // Only halo opacity breathes; the core stays visible and paused states stay still.
  let dot_color = animation.dot_color;
  canvas.rounded(
    RECT {
      left: layout.dot_x - 3,
      top: layout.dot_y - 3,
      right: layout.dot_x + 11,
      bottom: layout.dot_y + 11,
    },
    7.0,
    dot_color,
    pulse_alpha,
  )?;
  canvas.rounded(
    RECT {
      left: layout.dot_x,
      top: layout.dot_y,
      right: layout.dot_x + 8,
      bottom: layout.dot_y + 8,
    },
    4.0,
    dot_color,
    255,
  )?;
  let timer_text = recording_status_text(lang, phase, elapsed, timer_style)?;
  canvas.text(
    layout.timer_rect,
    &timer_text,
    status_text_style(phase),
    palette::TEXT,
  )?;
  #[cfg(windows)]
  if let TimerTextStyle::Gif { limit_secs } = timer_style {
    let width = (layout.timer_rect.right - layout.timer_rect.left).max(0);
    let filled = (f64::from(width)
      * (elapsed.as_secs_f64() / f64::from(limit_secs.max(1))).clamp(0.0, 1.0))
      as i32;
    let track = RECT {
      left: layout.timer_rect.left,
      right: layout.timer_rect.left + width,
      top: layout.background_rect.bottom - 5,
      bottom: layout.background_rect.bottom - 3,
    };
    canvas.fill(track, palette::SEPARATOR)?;
    if filled > 0 {
      canvas.fill(
        RECT {
          right: track.left + filled,
          ..track
        },
        if is_paused {
          palette::MUTED
        } else {
          palette::ACCENT
        },
      )?;
    }
  }
  canvas.fill(
    RECT {
      left: layout.divider_x,
      right: layout.divider_x + 1,
      top: layout.background_rect.top + metrics.divider_top_inset,
      bottom: layout.background_rect.bottom - metrics.divider_bottom_inset,
    },
    palette::SEPARATOR,
  )?;
  if let (Some(rect), Some(state)) = (layout.microphone_rect, animation.microphone) {
    // A lost microphone cannot switch; a muted one shows its crossed icon in the accent color.
    let enabled = state != MicrophoneState::Lost && phase.can_pause();
    let pushed = pressed == HoverTarget::Microphone && enabled;
    let hover_alpha = animation.hover[3];
    if (hover_alpha > 0 && enabled) || pushed {
      canvas.rounded(
        rect,
        metrics.button_radius as f32,
        if pushed {
          palette::SEPARATOR
        } else {
          palette::HOVER
        },
        if pushed { 255 } else { hover_alpha },
      )?;
    }
    let (icon, color) = match state {
      MicrophoneState::Audible => (ToolbarIcon::Microphone, palette::TEXT),
      MicrophoneState::Muted => (ToolbarIcon::MicrophoneMuted, palette::ACTIVE_ICON),
      MicrophoneState::Lost => (ToolbarIcon::MicrophoneMuted, palette::MUTED),
    };
    let left = rect.left + (rect.right - rect.left - 20) / 2;
    canvas.icon(
      RECT {
        left,
        right: left + 20,
        ..rect
      },
      icon,
      if enabled { color } else { palette::MUTED },
    )?;
  }
  let labels = crate::i18n::recording_controls(lang);
  for (rect, icon, label, _hovered, target) in [
    (
      layout.pause_rect,
      if is_paused {
        ToolbarIcon::Resume
      } else {
        ToolbarIcon::Pause
      },
      if is_paused {
        labels.resume
      } else {
        labels.pause
      },
      hover == HoverTarget::Pause,
      HoverTarget::Pause,
    ),
    (
      layout.stop_rect,
      ToolbarIcon::Stop,
      labels.stop,
      hover == HoverTarget::Stop,
      HoverTarget::Stop,
    ),
  ] {
    let enabled = icon == ToolbarIcon::Stop || phase.can_pause();
    let pushed = pressed == target && enabled;
    let hover_alpha = animation.hover[if icon == ToolbarIcon::Stop { 2 } else { 1 }];
    if (hover_alpha > 0 && enabled) || pushed {
      canvas.rounded(
        rect,
        metrics.button_radius as f32,
        if icon == ToolbarIcon::Stop {
          if pushed {
            [96, 44, 50]
          } else {
            palette::ACTIVE
          }
        } else if pushed {
          palette::SEPARATOR
        } else {
          palette::HOVER
        },
        if pushed { 255 } else { hover_alpha },
      )?;
    }
    let color = if icon != ToolbarIcon::Stop && !phase.can_pause() {
      palette::MUTED
    } else if icon == ToolbarIcon::Stop {
      crate::overlay::motion::blend_rgb(
        palette::TEXT,
        palette::ACTIVE_ICON,
        if pushed { 255 } else { hover_alpha },
      )
    } else {
      palette::TEXT
    };
    // Center icon + label as one group, measured as the canvas lays the label out.
    let text_width = canvas.measure_text(label, TextStyle::LABEL)?.ceil() as i32;
    let available = rect.right - rect.left - 26;
    let text_width = text_width.min(available.max(1));
    let left = rect.left + (rect.right - rect.left - text_width - 24) / 2;
    canvas.icon(
      RECT {
        left,
        right: left + 20,
        ..rect
      },
      icon,
      color,
    )?;
    canvas.text(
      RECT {
        left: left + 24,
        right: left + 24 + text_width,
        ..rect
      },
      label,
      TextStyle::LABEL,
      color,
    )?;
  }
  Ok(())
}

pub fn recording_status_text(
  lang: &str,
  phase: RecordingPhase,
  elapsed: Duration,
  style: TimerTextStyle,
) -> anyhow::Result<String> {
  let time = format_elapsed_hms(elapsed);
  let timer = match style {
    #[cfg(windows)]
    TimerTextStyle::Gif { limit_secs } => format!(
      "{time} / {}",
      format_elapsed_hms(Duration::from_secs(u64::from(limit_secs)))
    ),
    TimerTextStyle::Hms => time,
  };
  let key = match phase {
    RecordingPhase::Starting => "recording_starting",
    RecordingPhase::Pausing => "recording_pausing",
    RecordingPhase::Resuming => "recording_resuming",
    RecordingPhase::Paused | RecordingPhase::Recording => return Ok(timer),
  };
  let label = crate::i18n::native_settings(lang, key).map_err(anyhow::Error::msg)?;
  Ok(label)
}

pub fn format_elapsed_hms(elapsed: Duration) -> String {
  let secs = elapsed.as_secs();
  if secs < 3600 {
    return format!("{:02}:{:02}", secs / 60, secs % 60);
  }
  format!(
    "{:02}:{:02}:{:02}",
    secs / 3600,
    (secs % 3600) / 60,
    secs % 60
  )
}

/// What a painted toolbar showed, so an unchanged one is not painted again.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PaintKey {
  opacity: u8,
  hover_alpha: [u8; 4],
  microphone: Option<MicrophoneState>,
  dot_color: [u8; 3],
  pressed: HoverTarget,
  pulse_alpha: u8,
  phase: RecordingPhase,
  paused: bool,
  seconds: u64,
  hover: HoverTarget,
  position: (i32, i32),
}

/// What a click on the toolbar did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
  /// The recording is to stop: the toolbar closes.
  Stop,
  /// The toolbar shows a new state.
  Changed,
  Nothing,
}

/// The toolbar's state while a video records: the recorder's phase and time, pause
/// bookkeeping, hover and press feedback with their motion, and the fitted sizes.
pub struct ToolbarModel {
  pub motion: crate::overlay::motion::Motion,
  dot_phase: RecordingPhase,
  dot_from: [u8; 3],
  dot_color: [u8; 3],
  pub start_time: Instant,
  pub pause_state: PauseState,
  pub hover: HoverTarget,
  pub lang: String,
  pub phase: RecordingPhase,
  pub confirmed_elapsed: Option<Duration>,
  pub metrics: ToolbarMetrics,
  /// The microphone button's state; `None` shows no button.
  pub microphone: Option<MicrophoneState>,
  metric_key: Option<(RecordingPhase, usize, TimerTextStyle, bool)>,
  painted: Option<PaintKey>,
  /// The control pressed last and when, for the brief pressed look.
  pub pressed: Option<(HoverTarget, Instant)>,
}

impl ToolbarModel {
  pub fn new(start_time: Instant, lang: String) -> Self {
    Self {
      motion: crate::overlay::motion::Motion::new(),
      dot_phase: RecordingPhase::Starting,
      dot_from: status_dot_color(RecordingPhase::Starting),
      dot_color: status_dot_color(RecordingPhase::Starting),
      start_time,
      pause_state: PauseState::default(),
      hover: HoverTarget::None,
      lang,
      phase: RecordingPhase::Starting,
      confirmed_elapsed: None,
      metrics: TOOLBAR_METRICS,
      microphone: None,
      metric_key: None,
      painted: None,
      pressed: None,
    }
  }

  pub fn elapsed(&self, now: Instant) -> Duration {
    self
      .confirmed_elapsed
      .unwrap_or_else(|| self.pause_state.elapsed_since(self.start_time, now))
  }

  #[cfg(windows)]
  pub fn set_paused(&mut self, paused: bool, now: Instant) -> bool {
    self.pause_state.set_paused(paused, now)
  }

  #[cfg(windows)]
  pub fn acknowledge_pause(&mut self, paused: bool, elapsed: Duration, now: Instant) {
    self.start_time = now.checked_sub(elapsed).unwrap_or_else(|| {
      tracing::error!("Recorder elapsed duration exceeds the monotonic clock range");
      now
    });
    self.pause_state = PauseState::default();
    self.set_paused(paused, now);
    self.phase = if paused {
      RecordingPhase::Paused
    } else {
      RecordingPhase::Recording
    };
  }

  pub fn is_paused(&self) -> bool {
    self.pause_state.is_paused
  }

  pub fn pressed_target(&self, now: Instant) -> HoverTarget {
    match self.pressed {
      Some((target, started))
        if now.saturating_duration_since(started) < Duration::from_millis(160) =>
      {
        target
      },
      _ => HoverTarget::None,
    }
  }

  /// Whether the hover changed.
  pub fn update_hover(&mut self, hover: HoverTarget) -> bool {
    if self.hover == hover {
      return false;
    }
    self.hover = hover;
    true
  }

  /// Advances the motion and tells whether the toolbar at `position` looks different from its
  /// last painting.
  pub fn needs_paint(&mut self, position: (i32, i32)) -> bool {
    let now = Instant::now();
    let was_animating = self.motion.active();
    if self.dot_phase != self.phase {
      self.dot_from = self.dot_color;
      self.dot_phase = self.phase;
    }
    self.motion.update(
      true,
      self.phase as u8 + 1,
      match self.hover {
        HoverTarget::Drag => Some(60),
        HoverTarget::Microphone => Some(3),
        HoverTarget::Pause => Some(1),
        HoverTarget::Stop => Some(2),
        HoverTarget::None => None,
      },
      now,
    );
    self.dot_color = crate::overlay::motion::blend_rgb(
      self.dot_from,
      status_dot_color(self.phase),
      self.motion.popup_alpha(now),
    );
    let key = PaintKey {
      opacity: self.motion.toolbar_alpha(now),
      hover_alpha: [
        self.motion.hover_alpha(60, now),
        self.motion.hover_alpha(1, now),
        self.motion.hover_alpha(2, now),
        self.motion.hover_alpha(3, now),
      ],
      microphone: self.microphone,
      dot_color: self.dot_color,
      pressed: self.pressed_target(Instant::now()),
      pulse_alpha: recording_pulse_alpha(self.phase, self.start_time.elapsed()),
      phase: self.phase,
      paused: self.is_paused(),
      seconds: self.elapsed(Instant::now()).as_secs(),
      hover: self.hover,
      position,
    };
    if self.painted == Some(key) && (!was_animating || self.motion.active()) {
      return false;
    }
    self.painted = Some(key);
    true
  }

  /// The pulse, hover and dot animation as of `now`.
  pub fn animation(&self, now: Instant) -> ToolbarAnimation {
    ToolbarAnimation {
      opacity: self.motion.toolbar_alpha(now),
      hover: [
        self.motion.hover_alpha(60, now),
        self.motion.hover_alpha(1, now),
        self.motion.hover_alpha(2, now),
        self.motion.hover_alpha(3, now),
      ],
      dot_color: self.dot_color,
      microphone: self.microphone,
    }
  }

  pub fn pulse_alpha(&self, now: Instant) -> u8 {
    recording_pulse_alpha(self.phase, now.saturating_duration_since(self.start_time))
  }

  /// Sizes the toolbar for its current copy, when that changed since the last fit: the new
  /// metrics, which the caller places and then keeps in `metrics`.
  pub fn refit(
    &mut self,
    measure: &mut impl MeasureText,
    style: TimerTextStyle,
  ) -> Result<Option<ToolbarMetrics>> {
    let elapsed = self.elapsed(Instant::now());
    let microphone = self.microphone.is_some();
    let key = (
      self.phase,
      format_elapsed_hms(elapsed).len(),
      style,
      microphone,
    );
    if self.metric_key == Some(key) {
      return Ok(None);
    }
    let metrics = with_microphone(
      fitted_metrics(measure, &self.lang, self.phase, elapsed, style)?,
      microphone,
    );
    self.metric_key = Some(key);
    Ok(Some(metrics))
  }

  /// Follows the recorder: its phase, its own count of recorded time, and the microphone.
  pub fn sync_controls(&mut self, controls: &crate::state::RecordingControls) {
    use std::sync::atomic::Ordering;
    let now_paused = controls.paused();
    self.phase = if !controls.ready.load(Ordering::SeqCst) {
      RecordingPhase::Starting
    } else if controls.pause_pending.load(Ordering::SeqCst) {
      if now_paused {
        RecordingPhase::Resuming
      } else {
        RecordingPhase::Pausing
      }
    } else if now_paused {
      RecordingPhase::Paused
    } else {
      RecordingPhase::Recording
    };
    self.confirmed_elapsed = Some(Duration::from_millis(
      controls.elapsed_ms.load(Ordering::SeqCst),
    ));
    self.pause_state.sync_from_flag(now_paused, Instant::now());
    if !controls.microphone_pending() {
      self.microphone = controls.microphone();
    }
  }

  /// Acts on a click on `target`.
  pub fn click(
    &mut self,
    controls: &crate::state::RecordingControls,
    target: HoverTarget,
  ) -> Click {
    match target {
      HoverTarget::Stop => {
        controls.request_stop();
        Click::Stop
      },
      HoverTarget::Pause => {
        if !self.phase.can_pause() {
          return Click::Nothing;
        }
        let paused = !self.is_paused();
        controls.request_pause(paused);
        self.phase = if paused {
          RecordingPhase::Pausing
        } else {
          RecordingPhase::Resuming
        };
        Click::Changed
      },
      HoverTarget::Microphone => {
        let audible = match self.microphone {
          Some(MicrophoneState::Audible) => false,
          Some(MicrophoneState::Muted) => true,
          Some(MicrophoneState::Lost) | None => return Click::Nothing,
        };
        if !self.phase.can_pause() || controls.microphone_pending() {
          return Click::Nothing;
        }
        controls.request_microphone(audible);
        if !controls.microphone_pending() {
          return Click::Nothing;
        }
        // Shown at once; the recorder's answer corrects it if the switch is refused.
        self.microphone = Some(if audible {
          MicrophoneState::Audible
        } else {
          MicrophoneState::Muted
        });
        Click::Changed
      },
      HoverTarget::None | HoverTarget::Drag => Click::Nothing,
    }
  }
}
