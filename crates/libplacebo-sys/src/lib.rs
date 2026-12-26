//! Raw bindings to libplacebo, plus its header-only libav glue.
//!
//! The bindings are generated from the headers `build.rs` finds at build time, so they always match the installed library rather than a snapshot.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    reason = "bindgen emits C names, and the C API is the interface"
)]
#![allow(clippy::all, clippy::pedantic)]
#![allow(
    clippy::multiple_unsafe_ops_per_block,
    clippy::use_self,
    clippy::undocumented_unsafe_blocks,
    reason = "bindgen's declarations, not code: `Self` in a const, and one SAFETY
              story per generated impl"
)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

unsafe extern "C" {
    /// `pl_log_create`, behind a stable name.
    ///
    /// The C API's `pl_log_create` is a macro that expands to
    /// `pl_log_create_<PL_API_VER>`, so the symbol carries the installed
    /// library's version. `src/shim.c` expands the macro against the headers it
    /// was compiled with, and this is the one symbol callers link against.
    pub fn siphon_pl_log_create(params: *const pl_log_params) -> pl_log;
}

/// `libplacebo/utils/libav.h`: map libav `AVFrame`s (including `AV_PIX_FMT_VULKAN`
/// hw frames, with their `AVVkFrame` semaphores) to `pl_frame`s.
///
/// `AVFrame` is opaque here: pass the pointer from your libav bindings.
pub mod libav {
    use std::os::raw::c_void;

    use super::pl_frame;
    use super::pl_gpu;
    use super::pl_tex;

    /// `struct pl_avframe_params`.
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct pl_avframe_params {
        /// `const AVFrame *`. Required.
        pub frame: *const c_void,
        /// Four reusable textures, required for software frames; may be null for hw frames.
        pub tex: *mut pl_tex,
        pub map_dovi: bool,
        pub map_dovi_force: bool,
    }

    unsafe extern "C" {
        pub fn pl_map_avframe_ex(
            gpu: pl_gpu,
            out_frame: *mut pl_frame,
            params: *const pl_avframe_params,
        ) -> bool;
        pub fn pl_unmap_avframe(gpu: pl_gpu, frame: *mut pl_frame);
        /// Fills color/repr/planes metadata (not textures) from an `AVFrame`.
        pub fn pl_frame_from_avframe(out_frame: *mut pl_frame, frame: *const c_void);
    }
}
