//! The microphones Windows offers, for the settings picker.
use crate::{
  EngineError, Result,
  audio::devices::{Microphone, ordered},
};
use windows::{
  Win32::{
    Foundation::PROPERTYKEY,
    Media::Audio::*,
    System::{
      Com::{StructuredStorage::PropVariantClear, *},
      Variant::VT_LPWSTR,
    },
  },
  core::GUID,
};

/// `PKEY_Device_FriendlyName`: the name Windows shows in Sound settings.
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
  fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
  pid: 14,
};

/// Connected microphones, Windows' default first, then by name. Runs on its own thread so any
/// caller (an STA UI thread included) can ask.
pub fn microphones() -> Result<Vec<Microphone>> {
  std::thread::Builder::new()
    .name("microphone list".into())
    .spawn(|| {
      let _com = super::super::Apartment::new()?;
      list()
    })
    .map_err(|e| EngineError::io("microphone list thread", e))?
    .join()
    .map_err(|_| EngineError::protocol("Microphone list thread panicked"))?
}

fn list() -> Result<Vec<Microphone>> {
  // SAFETY: this thread owns an initialized MTA; every interface stays on it.
  unsafe {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
      .map_err(|e| EngineError::native("audio devices", e))?;
    // No microphone at all is not an error: the list is simply empty.
    let default = enumerator
      .GetDefaultAudioEndpoint(eCapture, eConsole)
      .ok()
      .and_then(|device| endpoint_id(&device).ok());
    let devices = enumerator
      .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
      .map_err(|e| EngineError::native("microphone list", e))?;
    let count = devices
      .GetCount()
      .map_err(|e| EngineError::native("microphone count", e))?;
    let mut found = Vec::with_capacity(count as usize);
    for index in 0..count.min(64) {
      let device = devices
        .Item(index)
        .map_err(|e| EngineError::native("microphone", e))?;
      let id = endpoint_id(&device)?;
      let name = friendly_name(&device).unwrap_or_else(|_| id.clone());
      found.push(Microphone { id, name });
    }
    Ok(ordered(found, default.as_deref()))
  }
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
  // SAFETY: GetId returns a CoTaskMem string this function frees after copying it.
  unsafe {
    let id = device
      .GetId()
      .map_err(|e| EngineError::native("microphone id", e))?;
    let text = id.to_string();
    CoTaskMemFree(Some(id.0.cast()));
    text.map_err(|_| EngineError::protocol("Microphone id is not valid UTF-16"))
  }
}

fn friendly_name(device: &IMMDevice) -> Result<String> {
  // SAFETY: a read-only property store; the PROPVARIANT is cleared once below.
  unsafe {
    let store = device
      .OpenPropertyStore(STGM_READ)
      .map_err(|e| EngineError::native("microphone properties", e))?;
    let mut value = store
      .GetValue(&FRIENDLY_NAME)
      .map_err(|e| EngineError::native("microphone name", e))?;
    let fields = &value.Anonymous.Anonymous;
    let name = if fields.vt == VT_LPWSTR && !fields.Anonymous.pwszVal.is_null() {
      fields.Anonymous.pwszVal.to_string().ok()
    } else {
      None
    };
    // Clearing only frees the copy Windows made; a failure leaves nothing to recover.
    let _ = PropVariantClear(&mut value);
    name
      .filter(|name| !name.trim().is_empty())
      .ok_or_else(|| EngineError::protocol("Microphone has no name"))
  }
}
