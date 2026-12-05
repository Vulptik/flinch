//! Buffers over anonymous shared memory for Wayland clients: the screenshot routes read the
//! compositor's copy from them, and the recording border and toolbar draw into them.

use anyhow::{Context, Result};
use std::os::fd::AsFd;
use wayland_client::{
  Dispatch, QueueHandle,
  protocol::{wl_buffer, wl_shm, wl_shm_pool},
};

/// A `width` by `height` buffer of `format` pixels with rows `stride` bytes apart, and its
/// memory. `name` labels the memory for debugging; `data` is the buffer's user data.
pub(crate) fn shm_buffer<D, U>(
  shm: &wl_shm::WlShm,
  handle: &QueueHandle<D>,
  name: &str,
  format: wl_shm::Format,
  (width, height, stride): (u32, u32, u32),
  data: U,
) -> Result<(wl_buffer::WlBuffer, memmap2::MmapMut)>
where
  D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, U> + 'static,
  U: Send + Sync + 'static,
{
  let size = u64::from(stride) * u64::from(height);
  let pool_size = i32::try_from(size).context("Buffer too large")?;
  let fd = rustix::fs::memfd_create(name, rustix::fs::MemfdFlags::CLOEXEC)
    .context("Cannot create shared memory")?;
  rustix::fs::ftruncate(&fd, size).context("Cannot size shared memory")?;
  let file = std::fs::File::from(fd);
  // SAFETY: the file is this process's own anonymous memory, sized just above and never resized;
  // the compositor and this process take turns with it, as each caller's protocol orders.
  let memory = unsafe { memmap2::MmapMut::map_mut(&file) }.context("Cannot map shared memory")?;
  let pool = shm.create_pool(file.as_fd(), pool_size, handle, ());
  let buffer = pool.create_buffer(
    0,
    width as i32,
    height as i32,
    stride as i32,
    format,
    handle,
    data,
  );
  pool.destroy();
  Ok((buffer, memory))
}
