//! The recording toolbar on Windows: the shared toolbar (`recording_bar.rs`) painted through
//! Direct2D chrome into a layered bitmap.

use std::time::Duration;

use crate::overlay::{
  chrome::{Icon, Renderer, Scene, TextStyle},
  gdi::layered::LayeredBitmap,
};
use windows::Win32::Foundation::RECT;

pub use crate::overlay::recording_bar::*;

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn draw_toolbar(
  bmp: &mut LayeredBitmap,
  renderer: &mut Renderer,
  layout: ToolbarLayout,
  metrics: ToolbarMetrics,
  hover: HoverTarget,
  is_paused: bool,
  elapsed: Duration,
  timer_style: TimerTextStyle,
  lang: &str,
) -> anyhow::Result<()> {
  draw_toolbar_state(
    bmp,
    renderer,
    layout,
    metrics,
    hover,
    is_paused,
    elapsed,
    timer_style,
    lang,
    if is_paused {
      RecordingPhase::Paused
    } else {
      RecordingPhase::Recording
    },
    32,
    HoverTarget::None,
  )
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn draw_toolbar_state(
  bmp: &mut LayeredBitmap,
  renderer: &mut Renderer,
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
) -> anyhow::Result<()> {
  draw_toolbar_animated(
    bmp,
    renderer,
    layout,
    metrics,
    hover,
    is_paused,
    elapsed,
    timer_style,
    lang,
    phase,
    pulse_alpha,
    pressed,
    ToolbarAnimation {
      opacity: 255,
      hover: [
        u8::from(hover == HoverTarget::Drag) * 255,
        u8::from(hover == HoverTarget::Pause) * 255,
        u8::from(hover == HoverTarget::Stop) * 255,
        u8::from(hover == HoverTarget::Microphone) * 255,
      ],
      dot_color: status_dot_color(phase),
      microphone: None,
    },
  )
}

/// Direct2D chrome as the shared toolbar's canvas: commands gather in a scene, measured
/// through the same renderer that draws them.
struct ChromeCanvas<'a> {
  scene: Scene,
  renderer: &'a mut Renderer,
}

impl MeasureText for Renderer {
  fn measure_text(&mut self, label: &str, style: TextStyle) -> anyhow::Result<f32> {
    Renderer::measure_text(self, label, style)
  }
}

impl MeasureText for ChromeCanvas<'_> {
  fn measure_text(&mut self, label: &str, style: TextStyle) -> anyhow::Result<f32> {
    self.renderer.measure_text(label, style)
  }
}

impl ToolbarCanvas for ChromeCanvas<'_> {
  fn panel(&mut self, rect: RECT) -> anyhow::Result<()> {
    self.scene.panel(rect)
  }

  fn rounded(&mut self, rect: RECT, radius: f32, color: [u8; 3], alpha: u8) -> anyhow::Result<()> {
    self.scene.rounded(rect, radius, color, alpha)
  }

  fn fill(&mut self, rect: RECT, color: [u8; 3]) -> anyhow::Result<()> {
    self.scene.fill(rect, color)
  }

  fn icon(&mut self, rect: RECT, icon: ToolbarIcon, color: [u8; 3]) -> anyhow::Result<()> {
    let icon = match icon {
      ToolbarIcon::Grip => Icon::Grip,
      ToolbarIcon::Microphone => Icon::Microphone,
      ToolbarIcon::MicrophoneMuted => Icon::MicrophoneMuted,
      ToolbarIcon::Pause => Icon::Pause,
      ToolbarIcon::Resume => Icon::Resume,
      ToolbarIcon::Stop => Icon::Stop,
    };
    self.scene.icon(rect, icon, color)
  }

  fn text(
    &mut self,
    rect: RECT,
    label: &str,
    style: TextStyle,
    color: [u8; 3],
  ) -> anyhow::Result<()> {
    self.scene.styled_text(rect, label, style, color)
  }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_toolbar_animated(
  bmp: &mut LayeredBitmap,
  renderer: &mut Renderer,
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
  animation: ToolbarAnimation,
) -> anyhow::Result<()> {
  let mut canvas = ChromeCanvas {
    scene: Scene::default(),
    renderer,
  };
  paint_toolbar(
    &mut canvas,
    layout,
    metrics,
    hover,
    is_paused,
    elapsed,
    timer_style,
    lang,
    phase,
    pulse_alpha,
    pressed,
    &animation,
  )?;
  let ChromeCanvas { scene, renderer } = canvas;
  renderer.render_with_opacity(bmp.dc, layout.background_rect, &scene, animation.opacity)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::overlay::recording_bar::{TIMER_RIGHT_PADDING, TIMER_TEXT_STYLE, status_text_style};
  use std::time::Instant;

  #[test]
  #[ignore = "explicit offscreen animated recording controls preview"]
  fn render_recording_motion_preview() {
    use crate::overlay::motion::{Motion, blend_rgb};
    use image::codecs::gif::{GifEncoder, Repeat};
    let output = std::path::PathBuf::from(
      std::env::var("FLINCH_RECORDING_PREVIEW_OUTPUT").expect("output directory"),
    );
    std::fs::create_dir_all(&output).expect("output");
    let mut encoder = GifEncoder::new_with_speed(
      std::fs::File::create(output.join("recording-motion.gif")).expect("GIF"),
      30,
    );
    encoder.set_repeat(Repeat::Infinite).expect("repeat");
    let mut renderers = [Renderer::default(), Renderer::default()];
    for frame in 0..120 {
      let phase = frame / 30;
      let age = Duration::from_millis((frame % 30) * 16);
      let hold = Duration::from_secs(1);
      let hover = if phase == 1 {
        HoverTarget::Pause
      } else if phase == 3 {
        HoverTarget::Stop
      } else {
        HoverTarget::None
      };
      let paused = phase >= 2;
      let state = if paused {
        RecordingPhase::Paused
      } else {
        RecordingPhase::Recording
      };
      let motion = Motion::preview(
        if phase == 0 { age } else { hold },
        if phase == 2 { age } else { hold },
        age,
        state as u8 + 1,
        match hover {
          HoverTarget::Pause => Some(1),
          HoverTarget::Stop => Some(2),
          _ => None,
        },
      );
      let mut bitmap = LayeredBitmap::new(520, 170).expect("canvas");
      bitmap.fill_rect(0, 0, 520, 170, 28, 28, 28, 255);
      for (index, style) in [TimerTextStyle::Hms, TimerTextStyle::Gif { limit_secs: 15 }]
        .into_iter()
        .enumerate()
      {
        let renderer = &mut renderers[index];
        let metrics =
          fitted_metrics(renderer, "en", state, Duration::from_secs(12), style).expect("measure");
        draw_toolbar_animated(
          &mut bitmap,
          renderer,
          toolbar_layout(metrics, 20, 20 + index as i32 * 74),
          metrics,
          hover,
          paused,
          Duration::from_secs(12),
          style,
          "en",
          state,
          32,
          HoverTarget::None,
          ToolbarAnimation {
            opacity: motion.toolbar_alpha(Instant::now()),
            hover: [
              0,
              motion.hover_alpha(1, Instant::now()),
              motion.hover_alpha(2, Instant::now()),
              0,
            ],
            microphone: None,
            dot_color: if phase == 2 {
              blend_rgb(
                status_dot_color(RecordingPhase::Recording),
                status_dot_color(state),
                motion.popup_alpha(Instant::now()),
              )
            } else {
              status_dot_color(state)
            },
          },
        )
        .expect("render animated HUD");
      }
      // SAFETY: flush owner-thread GDI writes before reading the owned bitmap.
      assert!(unsafe { windows::Win32::Graphics::Gdi::GdiFlush() }.as_bool());
      let mut pixels = bitmap.pixels_mut().to_vec();
      for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
      }
      if frame == 119 {
        image::save_buffer(
          output.join("recording-motion-settled.png"),
          &pixels,
          520,
          170,
          image::ColorType::Rgba8,
        )
        .expect("PNG");
      }
      encoder
        .encode_frame(image::Frame::from_parts(
          image::RgbaImage::from_raw(520, 170, pixels).expect("RGBA"),
          0,
          0,
          image::Delay::from_numer_denom_ms(16, 1),
        ))
        .expect("GIF frame");
    }
    for renderer in renderers {
      assert!(
        renderer.surface_misses <= 2,
        "transitions reuse HUD surfaces"
      );
    }
  }

  #[test]
  fn recording_pulse_stays_subtle_and_paused_timer_stays_identical() {
    let mut lowest = u8::MAX;
    let mut highest = 0;
    for millis in (0..5600).step_by(200) {
      let age = Duration::from_millis(millis);
      let alpha = recording_pulse_alpha(RecordingPhase::Recording, age);
      lowest = lowest.min(alpha);
      highest = highest.max(alpha);
      assert_eq!(recording_pulse_alpha(RecordingPhase::Paused, age), 32);
      assert!((22..=54).contains(&alpha));
    }
    assert!(highest > lowest);
    for lang in ["en", "fr", "de", "es", "it"] {
      for style in [TimerTextStyle::Hms, TimerTextStyle::Gif { limit_secs: 15 }] {
        let active = recording_status_text(
          lang,
          RecordingPhase::Recording,
          Duration::from_secs(12),
          style,
        )
        .expect("active timer");
        let paused =
          recording_status_text(lang, RecordingPhase::Paused, Duration::from_secs(12), style)
            .expect("paused timer");
        assert_eq!(active, paused);
        assert!(active.starts_with("00:12"));
      }
    }
  }

  #[test]
  fn hour_timers_fit_with_explicit_right_padding() {
    let mut renderer = Renderer::default();
    for lang in ["en", "fr", "de", "es", "it"] {
      for seconds in [3599, 3600, 359999, 360000] {
        for style in [
          TimerTextStyle::Hms,
          TimerTextStyle::Gif { limit_secs: 7200 },
        ] {
          let elapsed = Duration::from_secs(seconds);
          let metrics = fitted_metrics(
            &mut renderer,
            lang,
            RecordingPhase::Recording,
            elapsed,
            style,
          )
          .expect("hour layout");
          let layout = toolbar_layout(metrics, 0, 0);
          let text = recording_status_text(lang, RecordingPhase::Recording, elapsed, style)
            .expect("hour timer");
          let width = renderer
            .measure_text(&text, TIMER_TEXT_STYLE)
            .expect("hour text width");
          assert!(width <= (layout.timer_rect.right - layout.timer_rect.left) as f32);
          assert_eq!(
            layout.divider_x - layout.timer_rect.right,
            TIMER_RIGHT_PADDING
          );
        }
      }
    }
  }

  #[test]
  fn fitted_controls_are_compact_and_pause_targets_stay_stable() {
    let mut renderer = Renderer::default();
    for lang in ["en", "fr", "de", "es", "it"] {
      let active = fitted_metrics(
        &mut renderer,
        lang,
        RecordingPhase::Recording,
        Duration::from_secs(12),
        TimerTextStyle::Hms,
      )
      .expect("active layout");
      let paused = fitted_metrics(
        &mut renderer,
        lang,
        RecordingPhase::Paused,
        Duration::from_secs(12),
        TimerTextStyle::Hms,
      )
      .expect("paused layout");
      assert_eq!(active.width, paused.width);
      let labels = crate::i18n::recording_controls(lang);
      for (label, width) in [
        (labels.pause, active.pause_width),
        (labels.resume, active.pause_width),
        (labels.stop, active.stop_width),
      ] {
        assert!(
          renderer
            .measure_text(label, TextStyle::LABEL)
            .expect("label width")
            <= (width - 28) as f32
        );
      }
      if lang == "en" {
        assert!(active.width < 310, "English video bar: {}", active.width);
        assert!(active.pause_width < 95);
        assert!(active.stop_width < 75);
        let gif = fitted_metrics(
          &mut renderer,
          lang,
          RecordingPhase::Recording,
          Duration::from_secs(12),
          TimerTextStyle::Gif { limit_secs: 15 },
        )
        .expect("GIF layout");
        assert!(gif.width < 360, "English GIF bar: {}", gif.width);
      }
    }
  }

  #[test]
  fn status_labels_fit_in_every_locale_and_phase() {
    let mut renderer = Renderer::default();
    for lang in ["en", "fr", "de", "es", "it"] {
      for phase in [
        RecordingPhase::Starting,
        RecordingPhase::Recording,
        RecordingPhase::Paused,
        RecordingPhase::Pausing,
        RecordingPhase::Resuming,
      ] {
        for style in [TimerTextStyle::Hms, TimerTextStyle::Gif { limit_secs: 15 }] {
          let metrics = fitted_metrics(&mut renderer, lang, phase, Duration::from_secs(12), style)
            .expect("measured layout");
          let layout = toolbar_layout(metrics, 0, 0);
          let text = recording_status_text(lang, phase, Duration::from_secs(12), style)
            .expect("status copy");
          let width = renderer
            .measure_text(&text, status_text_style(phase))
            .expect("status measurement");
          assert!(
            width <= (layout.timer_rect.right - layout.timer_rect.left) as f32,
            "{lang}: {text} does not fit ({width})"
          );
        }
      }
    }
    assert_eq!(format_elapsed_hms(Duration::from_secs(12)), "00:12");
    assert_eq!(format_elapsed_hms(Duration::from_secs(3723)), "01:02:03");
    assert!(!RecordingPhase::Starting.can_pause());
    assert!(!RecordingPhase::Pausing.can_pause());
    assert!(!RecordingPhase::Resuming.can_pause());
  }

  #[test]
  fn buttons_and_grip_highlight_sit_evenly_inside_the_panel_so_their_corners_follow_it() {
    let layout = toolbar_layout(TOOLBAR_METRICS, 100, 200);
    let panel = layout.background_rect;
    let gap = BTN_TOP_OFFSET;
    assert_eq!(layout.stop_rect.top - panel.top, gap);
    assert_eq!(panel.bottom - layout.stop_rect.bottom, gap);
    assert_eq!(
      panel.right - layout.stop_rect.right,
      gap,
      "Stop sits at the edge"
    );
    assert_eq!(
      BTN_RADIUS as f32,
      crate::overlay::chrome::inner_radius(gap as f32)
    );
  }

  #[test]
  fn grip_and_buttons_have_separate_hit_regions() {
    let layout = toolbar_layout(TOOLBAR_METRICS, 100, 200);
    assert_eq!(toolbar_hover(110, 220, layout), HoverTarget::Drag);
    assert_eq!(toolbar_hover(160, 220, layout), HoverTarget::None);
    assert_eq!(
      toolbar_hover(layout.pause_rect.left, 220, layout),
      HoverTarget::Pause
    );
    assert_eq!(
      toolbar_hover(layout.stop_rect.left, 220, layout),
      HoverTarget::Stop
    );
    assert_eq!(toolbar_hover(99, 220, layout), HoverTarget::None);
  }

  #[test]
  fn pause_state_excludes_completed_and_current_pauses() {
    let start = Instant::now();
    let mut state = PauseState::default();

    state.set_paused(true, start + Duration::from_secs(4));
    state.set_paused(false, start + Duration::from_secs(7));
    state.set_paused(true, start + Duration::from_secs(9));

    let elapsed = state.elapsed_since(start, start + Duration::from_secs(12));
    assert_eq!(elapsed, Duration::from_secs(6));
  }

  #[test]
  fn recording_chrome_is_transparent_and_localized_labels_fit() {
    let layout = toolbar_layout(TOOLBAR_METRICS, 0, 0);
    let mut renderer = Renderer::default();
    let mut bitmap = LayeredBitmap::new(TOOLBAR_W, TOOLBAR_H).expect("toolbar");
    for lang in ["en", "fr", "de", "es", "it"] {
      let metrics = fitted_metrics(
        &mut renderer,
        lang,
        RecordingPhase::Recording,
        Duration::from_secs(3723),
        TimerTextStyle::Hms,
      )
      .expect("localized layout");
      let measured_layout = toolbar_layout(metrics, 0, 0);
      let labels = crate::i18n::recording_controls(lang);
      for (label, rect) in [
        (labels.pause, measured_layout.pause_rect),
        (labels.resume, measured_layout.pause_rect),
        (labels.stop, measured_layout.stop_rect),
      ] {
        let width = renderer
          .measure_text(label, TextStyle::LABEL)
          .expect("measure label");
        assert!(
          width <= (rect.right - rect.left - 28) as f32,
          "{lang}: {label} must fit beside its icon"
        );
      }
      for paused in [false, true] {
        bitmap.clear();
        draw_toolbar(
          &mut bitmap,
          &mut renderer,
          layout,
          TOOLBAR_METRICS,
          HoverTarget::Pause,
          paused,
          Duration::from_secs(3723),
          TimerTextStyle::Hms,
          lang,
        )
        .expect("render controls");
        let pixels = bitmap.pixels_mut();
        assert_eq!(&pixels[..4], &[0, 0, 0, 0]);
        assert!(
          pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3].iter().all(|channel| *channel <= p[3]))
        );
        assert!(
          pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[3] < 255)
        );
      }
    }
    assert_eq!(renderer.surface_misses, 1);
    // Grip, pause, resume and stop.
    assert_eq!(renderer.icon_misses, 4);
    assert_eq!(layout.pause_rect.top, 4);
    assert_eq!(TOOLBAR_H - layout.pause_rect.bottom, 4);
  }

  #[test]
  #[ignore = "explicit native recording control previews"]
  fn render_recording_previews() {
    let output = std::path::PathBuf::from(
      std::env::var("FLINCH_RECORDING_PREVIEW_OUTPUT").expect("output directory"),
    );
    std::fs::create_dir_all(&output).expect("create output");
    let mut renderer = Renderer::default();
    for lang in ["en", "fr", "de", "es", "it"] {
      for (case, paused, hover, timer) in [
        ("starting", false, HoverTarget::None, TimerTextStyle::Hms),
        ("pausing", false, HoverTarget::None, TimerTextStyle::Hms),
        ("resuming", true, HoverTarget::None, TimerTextStyle::Hms),
        ("drag-hover", false, HoverTarget::Drag, TimerTextStyle::Hms),
        (
          "gif-paused",
          true,
          HoverTarget::None,
          TimerTextStyle::Gif { limit_secs: 15 },
        ),
        ("recording", false, HoverTarget::None, TimerTextStyle::Hms),
        ("hours", false, HoverTarget::None, TimerTextStyle::Hms),
        (
          "gif-hours",
          false,
          HoverTarget::None,
          TimerTextStyle::Gif { limit_secs: 7200 },
        ),
        (
          "pause-hover",
          false,
          HoverTarget::Pause,
          TimerTextStyle::Hms,
        ),
        ("paused", true, HoverTarget::None, TimerTextStyle::Hms),
        (
          "resume-hover",
          true,
          HoverTarget::Pause,
          TimerTextStyle::Hms,
        ),
        ("stop-hover", false, HoverTarget::Stop, TimerTextStyle::Hms),
        (
          "gif",
          false,
          HoverTarget::None,
          TimerTextStyle::Gif { limit_secs: 15 },
        ),
      ] {
        let phase = match case {
          "starting" => RecordingPhase::Starting,
          "pausing" => RecordingPhase::Pausing,
          "resuming" => RecordingPhase::Resuming,
          _ if paused => RecordingPhase::Paused,
          _ => RecordingPhase::Recording,
        };
        let elapsed = Duration::from_secs(if case.ends_with("hours") { 3723 } else { 12 });
        let metrics =
          fitted_metrics(&mut renderer, lang, phase, elapsed, timer).expect("measure controls");
        let mut bitmap = LayeredBitmap::new(metrics.width, metrics.height).expect("toolbar");
        draw_toolbar_state(
          &mut bitmap,
          &mut renderer,
          toolbar_layout(metrics, 0, 0),
          metrics,
          hover,
          paused,
          elapsed,
          timer,
          lang,
          phase,
          recording_pulse_alpha(phase, Duration::from_millis(1400)),
          HoverTarget::None,
        )
        .expect("render toolbar");
        let mut rgba = vec![0u8; (metrics.width * metrics.height * 4) as usize];
        for (dst, src) in rgba
          .as_chunks_mut::<4>()
          .0
          .iter_mut()
          .zip(bitmap.pixels_mut().as_chunks::<4>().0)
        {
          let inverse = 255 - u16::from(src[3]);
          for (d, s) in [(0, 2), (1, 1), (2, 0)] {
            dst[d] = (u16::from(src[s]) + 28 * inverse / 255).min(255) as u8;
          }
          dst[3] = 255;
        }
        image::save_buffer(
          output.join(format!("recording-{lang}-{case}.png")),
          &rgba,
          metrics.width as u32,
          metrics.height as u32,
          image::ColorType::Rgba8,
        )
        .expect("save preview");
      }
    }
  }

  #[test]
  fn toolbar_layout_produces_expected_button_rects() {
    let layout = toolbar_layout(TOOLBAR_METRICS, 100, 200);
    assert_eq!(layout.pause_rect.left, 342);
    assert_eq!(layout.pause_rect.right, 446);
    assert_eq!(layout.stop_rect.left, 454);
    assert_eq!(layout.stop_rect.right, 524);
  }

  #[test]
  fn hover_resolution_prefers_pause_then_stop_then_none() {
    let layout = toolbar_layout(TOOLBAR_METRICS, 0, 0);
    assert_eq!(
      hover_from_point(
        layout.pause_rect.left + 1,
        layout.pause_rect.top + 1,
        layout.pause_rect,
        layout.stop_rect
      ),
      HoverTarget::Pause
    );
    assert_eq!(
      hover_from_point(
        layout.stop_rect.left + 1,
        layout.stop_rect.top + 1,
        layout.pause_rect,
        layout.stop_rect
      ),
      HoverTarget::Stop
    );
    assert_eq!(
      hover_from_point(1, 1, layout.pause_rect, layout.stop_rect),
      HoverTarget::None
    );
  }
}

#[cfg(test)]
mod microphone_tests {
  use super::*;

  /// Every microphone state draws its button: hovered, pressed, or disabled while lost.
  #[test]
  fn the_microphone_button_draws_each_state_hovered_or_pressed() {
    let metrics = with_microphone(TOOLBAR_METRICS, true);
    let layout = toolbar_layout(metrics, 0, 0);
    let mic = layout.microphone_rect.expect("microphone button");
    let mut renderer = Renderer::default();
    let mut bitmap = LayeredBitmap::new(metrics.width, TOOLBAR_H).expect("toolbar");
    let mut drawn = Vec::new();
    for state in [
      MicrophoneState::Audible,
      MicrophoneState::Muted,
      MicrophoneState::Lost,
    ] {
      for (pressed, hover) in [
        (HoverTarget::None, 0),
        (HoverTarget::None, 200),
        (HoverTarget::Microphone, 0),
      ] {
        bitmap.clear();
        draw_toolbar_animated(
          &mut bitmap,
          &mut renderer,
          layout,
          metrics,
          HoverTarget::None,
          false,
          Duration::from_secs(5),
          TimerTextStyle::Hms,
          "en",
          RecordingPhase::Recording,
          120,
          pressed,
          ToolbarAnimation {
            opacity: 255,
            hover: [0, 0, 0, hover],
            dot_color: status_dot_color(RecordingPhase::Recording),
            microphone: Some(state),
          },
        )
        .expect("render controls");
        let width = metrics.width as usize;
        let pixels = bitmap.pixels_mut();
        let button: Vec<u8> = (mic.top..mic.bottom)
          .flat_map(|y| {
            let row = y as usize * width * 4;
            pixels[row + mic.left as usize * 4..row + mic.right as usize * 4].to_vec()
          })
          .collect();
        drawn.push(button);
      }
    }
    // Muted and audible differ; a lost microphone ignores hover and presses.
    assert_ne!(drawn[0], drawn[3]);
    assert_ne!(drawn[0], drawn[1]);
    assert_ne!(drawn[0], drawn[2]);
    assert_eq!(drawn[6], drawn[7]);
    assert_eq!(drawn[6], drawn[8]);
  }

  #[test]
  fn the_microphone_button_sits_before_pause_and_moves_the_actions_right() {
    let plain = toolbar_layout(TOOLBAR_METRICS, 0, 0);
    assert!(plain.microphone_rect.is_none());
    let metrics = with_microphone(TOOLBAR_METRICS, true);
    assert_eq!(metrics.width, TOOLBAR_METRICS.width + MICROPHONE_SECTION_W);
    assert_eq!(
      with_microphone(metrics, true).width,
      metrics.width,
      "idempotent"
    );
    assert_eq!(with_microphone(metrics, false).width, TOOLBAR_METRICS.width);
    let layout = toolbar_layout(metrics, 0, 0);
    let mic = layout.microphone_rect.expect("microphone button");
    assert!(mic.left >= metrics.timer_width && mic.right <= layout.pause_rect.left);
    assert_eq!(
      layout.pause_rect.left - plain.pause_rect.left,
      MICROPHONE_SECTION_W
    );
    assert_eq!(
      layout.stop_rect.right - plain.stop_rect.right,
      MICROPHONE_SECTION_W
    );
    let center = ((mic.left + mic.right) / 2, (mic.top + mic.bottom) / 2);
    assert_eq!(
      toolbar_hover(center.0, center.1, layout),
      HoverTarget::Microphone
    );
    assert_eq!(
      toolbar_hover(center.0, center.1, plain),
      HoverTarget::Pause,
      "without a microphone that spot is Pause"
    );
  }
}
