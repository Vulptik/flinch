/// Per-capture choices for a selection overlay.
#[derive(Debug, Clone, Copy, Default)]
pub struct SelectionOptions {
  pub hold_on_release: bool,
  pub magnifier: bool,
  pub too_small: &'static str,
  /// Shown until the selection is chosen, only when the screenshot editor is available; see
  /// `edit_hint_for`.
  pub edit_hint: &'static str,
  /// The Color Picker: the undimmed frozen screen and the picker lens, where a press, Enter or
  /// Space confirms the single pixel under the pointer. Nothing else of a selection applies.
  pub pick: bool,
}

impl SelectionOptions {
  pub fn for_app(app: &crate::app::context::AppHandle) -> Self {
    let language = crate::i18n::get_lang(app);
    Self {
      hold_on_release: false,
      magnifier: crate::config::Config::current(app).selection_magnifier,
      too_small: crate::i18n::selection_too_small(&language),
      edit_hint: crate::i18n::selection_edit_hint(&language),
      pick: false,
    }
  }
}

/// Alt opens the editor only where one exists, and Capture and Edit needs no reminder.
pub(crate) fn edit_hint_for(options: &SelectionOptions, has_editor: bool) -> Option<&'static str> {
  (has_editor && !options.hold_on_release && !options.edit_hint.is_empty())
    .then_some(options.edit_hint)
}
