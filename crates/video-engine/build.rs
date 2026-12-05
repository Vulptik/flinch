/// Intel's oneVPL dispatcher sources (unmodified, `native/vpl/dispatcher/src`), as listed by
/// libvpl 2.17.0's own CMakeLists.txt for Windows.
const VPL_DISPATCHER: [&str; 18] = [
  "windows/main.cpp",
  "windows/mfx_critical_section.cpp",
  "windows/mfx_dispatcher.cpp",
  "windows/mfx_dispatcher_log.cpp",
  "windows/mfx_driver_store_loader.cpp",
  "windows/mfx_dxva2_device.cpp",
  "windows/mfx_function_table.cpp",
  "windows/mfx_library_iterator.cpp",
  "windows/mfx_load_dll.cpp",
  "windows/mfx_win_reg_key.cpp",
  "mfx_dispatcher_vpl.cpp",
  "mfx_dispatcher_vpl_loader.cpp",
  "mfx_dispatcher_vpl_config.cpp",
  "mfx_dispatcher_vpl_lowlatency.cpp",
  "mfx_dispatcher_vpl_log.cpp",
  "mfx_dispatcher_vpl_msdk.cpp",
  "mfx_config_interface/mfx_config_interface.cpp",
  "mfx_config_interface/mfx_config_interface_string_api.cpp",
];

fn main() {
  for path in [
    "native/amf_bridge.cpp",
    "native/amf",
    "native/nvenc_bridge.c",
    "native/nvenc",
    "native/qsv_bridge.cpp",
    "native/vpl",
  ] {
    println!("cargo:rerun-if-changed={path}");
  }
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
    cc::Build::new()
      .cpp(true)
      .std("c++17")
      .file("native/amf_bridge.cpp")
      .include("native")
      .define("WIN32_LEAN_AND_MEAN", None)
      .define("NOMINMAX", None)
      .flag_if_supported("/EHsc")
      .compile("flinch_amf_bridge");
    cc::Build::new()
      .file("native/nvenc_bridge.c")
      .include("native")
      .define("WIN32_LEAN_AND_MEAN", None)
      .define("NOMINMAX", None)
      .compile("flinch_nvenc_bridge");
    let mut vpl = cc::Build::new();
    vpl
      .cpp(true)
      .std("c++17")
      .file("native/qsv_bridge.cpp")
      .files(
        VPL_DISPATCHER
          .iter()
          .map(|file| format!("native/vpl/dispatcher/src/{file}")),
      )
      .include("native/vpl")
      .include("native/vpl/dispatcher")
      .define("MFX_DEPRECATED_OFF", None)
      .define("NOMINMAX", None)
      .define("UNICODE", None)
      .define("_UNICODE", None)
      // Vendor sources are compiled as published; their warnings are not Flinch's to fix.
      .warnings(false)
      .flag_if_supported("/EHsc");
    vpl.compile("flinch_qsv_bridge");
    for library in [
      "advapi32", "ole32", "dxgi", "d3d9", "cfgmgr32", "setupapi", "gdi32",
    ] {
      println!("cargo:rustc-link-lib={library}");
    }
  }
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
    println!("cargo:rerun-if-changed=native/x264");
    println!("cargo:rerun-if-changed=native/x264_bridge.c");
    if let Err(error) = build_x264() {
      eprintln!("x264 build failed: {error}");
      std::process::exit(1);
    }
  }
}

/// Builds the vendored x264 (`native/x264`) out of tree as a static, position-independent
/// library with no command-line tool or optional inputs, then the C bridge over it. x264's
/// assembly needs nasm; a missing nasm fails the build rather than falling back to slow C.
fn build_x264() -> Result<(), Box<dyn std::error::Error>> {
  let source = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR")?).join("native/x264");
  let build = std::path::Path::new(&std::env::var("OUT_DIR")?).join("x264");
  std::fs::create_dir_all(&build)?;
  // `configure` runs these directly, but a checkout made on Windows (or a source archive of one)
  // carries no executable bit, so they are made runnable first.
  #[cfg(unix)]
  for script in ["config.guess", "config.sub", "version.sh"] {
    use std::os::unix::fs::PermissionsExt;
    let path = source.join(script);
    let mut permissions = std::fs::metadata(&path)?.permissions();
    if permissions.mode() & 0o111 != 0o111 {
      permissions.set_mode(permissions.mode() | 0o111);
      std::fs::set_permissions(&path, permissions)
        .map_err(|error| format!("Cannot make {} runnable: {error}", path.display()))?;
    }
  }
  let configured = std::process::Command::new("bash")
    .arg(source.join("configure"))
    .args([
      "--enable-static",
      "--enable-pic",
      "--disable-cli",
      "--disable-opencl",
      "--disable-avs",
      "--disable-swscale",
      "--disable-lavf",
      "--disable-ffms",
      "--disable-gpac",
      "--disable-lsmash",
      "--bit-depth=8",
      "--chroma-format=420",
    ])
    .current_dir(&build)
    .status()?;
  if !configured.success() {
    return Err(format!("x264 configure exited with {configured} (is nasm installed?)").into());
  }
  let jobs = std::env::var("NUM_JOBS").unwrap_or_else(|_| "1".to_owned());
  let made = std::process::Command::new("make")
    .args([format!("-j{jobs}"), "lib-static".to_owned()])
    .current_dir(&build)
    .status()?;
  if !made.success() {
    return Err(format!("x264 make exited with {made}").into());
  }
  // The bridge links before x264, so its static library is named first.
  cc::Build::new()
    .file("native/x264_bridge.c")
    .include(&source)
    .include(&build)
    .compile("flinch_x264_bridge");
  println!("cargo:rustc-link-search=native={}", build.display());
  println!("cargo:rustc-link-lib=static=x264");
  println!("cargo:rustc-link-lib=m");
  println!("cargo:rustc-link-lib=pthread");
  Ok(())
}
