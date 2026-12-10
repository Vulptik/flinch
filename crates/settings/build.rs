fn main() -> Result<(), Box<dyn std::error::Error>> {
  #[cfg(feature = "ui")]
  build_ui()?;
  Ok(())
}

#[cfg(feature = "ui")]
fn build_ui() -> Result<(), Box<dyn std::error::Error>> {
  use std::{env, fs, path::PathBuf};
  let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
  let output = PathBuf::from(env::var("OUT_DIR")?);
  let repo = root.join("../..");
  let locales = ["en", "fr", "de", "es", "it"];
  let mut catalogs = Vec::new();
  for locale in locales {
    let path = repo.join("messages").join(format!("{locale}.json"));
    println!("cargo:rerun-if-changed={}", path.display());
    catalogs.push(serde_json::from_str::<
      serde_json::Map<String, serde_json::Value>,
    >(&fs::read_to_string(path)?)?);
  }
  let mut copy = String::from(
    "export global Copy {\n    in-out property <int> language: 0;\n    out property <string> version: \"",
  );
  copy.push_str(env!("CARGO_PKG_VERSION"));
  copy.push_str("\";\n");
  for key in catalogs[0].keys() {
    let values = catalogs
      .iter()
      .map(|catalog| {
        catalog
          .get(key)
          .and_then(serde_json::Value::as_str)
          .ok_or_else(|| format!("Missing string translation: {key}"))
          .and_then(|value| serde_json::to_string(value).map_err(|error| error.to_string()))
      })
      .collect::<Result<Vec<_>, _>>()?;
    copy.push_str(&format!(
      "    out property <string> {key}: [{}][language];\n",
      values.join(", ")
    ));
  }
  for key in [
    "sidebar_tools",
    "system_configuration",
    "system_preferences",
    "notifications_behavior",
    "screenshots_image",
    "videos_recording",
    "tools_options",
    "ocr_recognized",
    "screenshots_gif_recording",
    "hotkeys_screenshots",
    "hotkeys_videos",
    "about_support",
    "about_diagnostics",
    "about_more",
    "files_folder",
    "files_new_subfolder",
  ] {
    let values = catalogs
      .iter()
      .map(|catalog| {
        let value = catalog
          .get(key)
          .and_then(serde_json::Value::as_str)
          .ok_or_else(|| format!("Missing heading: {key}"))?;
        Ok(serde_json::to_string(&value.to_uppercase())?)
      })
      .collect::<Result<Vec<String>, Box<dyn std::error::Error>>>()?;
    copy.push_str(&format!(
      "    out property <string> {key}_upper: [{}][language];\n",
      values.join(", ")
    ));
  }
  copy.push_str("}\n");
  // Outside Windows there is no Segoe UI, so the settings windows embed Inter (SIL OFL, see
  // ui/fonts/), and the app's selection overlay is drawn in Slint. Both ride on generated files so
  // Windows builds stay exactly as they are.
  let portable = env::var("CARGO_CFG_TARGET_OS")? != "windows";
  let mut entry = root.join("ui/settings.slint");
  if portable {
    let font = root.join("ui/fonts/Inter-VariableFont.ttf");
    println!("cargo:rerun-if-changed={}", font.display());
    let font = serde_json::to_string(&font.display().to_string())?;
    copy.insert_str(0, &format!("import {font};\n"));
    let settings = serde_json::to_string(&entry.display().to_string())?;
    let overlay = root.join("ui/selection-overlay.slint");
    println!("cargo:rerun-if-changed={}", overlay.display());
    let overlay = serde_json::to_string(&overlay.display().to_string())?;
    let dialog = root.join("ui/task-dialog.slint");
    println!("cargo:rerun-if-changed={}", dialog.display());
    let dialog = serde_json::to_string(&dialog.display().to_string())?;
    let pin = root.join("ui/pin-window.slint");
    println!("cargo:rerun-if-changed={}", pin.display());
    let pin = serde_json::to_string(&pin.display().to_string())?;
    entry = output.join("linux.slint");
    write_if_changed(
      &entry,
      &format!(
        "export * from {settings};\nexport {{ SelectionOverlay, ToolbarButton, EditorHandle, WidthRow, TextOffset, HintPill }} from {overlay};\nexport {{ TaskDialogWindow, TaskDialogButtonData }} from {dialog};\nexport {{ PinWindow }} from {pin};\n"
      ),
    )?;
  }
  write_if_changed(&output.join("copy.slint"), &copy)?;
  let config = slint_build::CompilerConfiguration::new()
    .with_style("fluent".into())
    .with_include_paths(vec![output]);
  slint_build::compile_with_config(entry, config)?;
  #[cfg(windows)]
  {
    println!("cargo:rerun-if-changed=../../windows/app.manifest");
    println!("cargo:rerun-if-changed=../../icons/icon.ico");
    winresource::WindowsResource::new()
      .set_icon("../../icons/icon.ico")
      .set_manifest_file("../../windows/app.manifest")
      .compile()?;
  }
  Ok(())
}

/// Writes a generated Slint file only when its text changes. The Slint compiler marks every file
/// it reads as a build input, so a rewrite on each run would make this script, and every crate
/// built on it, stale on every build.
#[cfg(feature = "ui")]
fn write_if_changed(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
  if std::fs::read_to_string(path).is_ok_and(|current| current == contents) {
    return Ok(());
  }
  std::fs::write(path, contents)
}
