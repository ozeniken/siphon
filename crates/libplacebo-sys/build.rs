//! Builds the bindings, the libav glue, the `pl_log_create` shim, the link
//! directives and (on Windows) the DLL copy for the libplacebo this repository
//! links.
//!
//! `LIBPLACEBO_SOURCE` selects where the library comes from:
//!
//! * `system` — pkg-config. The default on both platforms.
//! * `prefix` — a `meson install` prefix named explicitly by
//!   `LIBPLACEBO_PREFIX`. The flake's Windows build uses it.
//!
//! `LIBPLACEBO_LINK` picks `dynamic` (the default) or `static`.
//!
//! Discovery is declarative (`[package.metadata.system-deps]` in `Cargo.toml`)
//! and belongs to `system-deps`: pkg-config, with `LIBPLACEBO_PREFIX` as an
//! explicit override. Nothing here compiles libplacebo; `nix/msvc.nix` does.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// The user's home directory, as the scoop/splat/vulkan defaults are relative to
/// it. Windows always sets `USERPROFILE`; `HOME` covers the MSYS shell.
fn home() -> PathBuf {
    env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// Scoop's root: `%SCOOP%`, else `~/scoop` (scoop's own default).
fn scoop() -> PathBuf {
    env::var_os("SCOOP").map_or_else(|| home().join("scoop"), PathBuf::from)
}

/// The scoop `FFmpeg` package.
fn default_ffmpeg() -> PathBuf {
    scoop().join("apps/ffmpeg-shared/current")
}

/// The Vulkan SDK, for `vulkan/vulkan.h`.
fn default_vulkan() -> PathBuf {
    scoop().join("apps/vulkan/current")
}

/// The xwin splat holding the MSVC CRT and Windows SDK: `%XWIN_SYS_ROOT%`, else
/// the flattened `~/.cache/xwin` the cross-check notes splat into, else xwin's
/// own cache default.
fn default_splat() -> PathBuf {
    if let Some(root) = env::var_os("XWIN_SYS_ROOT") {
        return PathBuf::from(root);
    }
    let cache = home().join(".cache/xwin");
    if cache.join("crt").is_dir() {
        return cache;
    }
    home().join(".xwin-cache/splat")
}

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-changed=src/libav.c");
    for knob in [
        "LIBPLACEBO_SOURCE",
        "LIBPLACEBO_LINK",
        "LIBPLACEBO_PREFIX",
        "FFMPEG_DIR",
        "VULKAN_SDK",
        "LIBPLACEBO_SPLAT",
        "LIBCLANG_PATH",
        // The defaults below are relative to these.
        "SCOOP",
        "XWIN_SYS_ROOT",
        "USERPROFILE",
        "HOME",
    ] {
        println!("cargo:rerun-if-env-changed={knob}");
    }
    // Build scripts run on the host but serve the *target*: `cfg(windows)` here
    // would describe the host, so cross-compiling needs Cargo's target variable.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows();
    } else {
        linux();
    }
}

// --------------------------------------------------------------- selection

/// Where libplacebo comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    System,
    Prefix,
}

impl Source {
    fn from_env() -> Self {
        match env::var("LIBPLACEBO_SOURCE") {
            Ok(value) => match value.as_str() {
                "system" => Self::System,
                "prefix" => Self::Prefix,
                other => panic!("LIBPLACEBO_SOURCE={other:?}; expected system or prefix"),
            },
            Err(_) if env::var_os("LIBPLACEBO_PREFIX").is_some() => Self::Prefix,
            Err(_) => Self::System,
        }
    }
}

/// How the library is linked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Dynamic,
    Static,
}

impl Link {
    fn from_env() -> Self {
        match env::var("LIBPLACEBO_LINK").as_deref() {
            Ok("static") => Self::Static,
            Ok("dynamic") | Err(_) => Self::Dynamic,
            Ok(other) => panic!("LIBPLACEBO_LINK={other:?}; expected dynamic or static"),
        }
    }
}

/// Names a prefix through system-deps' environment-variable override, which is
/// how a pkg-config-less platform (Windows) still goes through one discovery
/// path.
fn use_prefix(prefix: &Path, lib: &str) {
    let dirs: Vec<PathBuf> = ["lib", "lib64"]
        .iter()
        .map(|part| prefix.join(part))
        .filter(|dir| dir.is_dir())
        .collect();
    assert!(
        !dirs.is_empty(),
        "no lib or lib64 directory under {}",
        prefix.display()
    );
    let search = env::join_paths(&dirs).expect("lib directories are valid paths");

    set_env("SYSTEM_DEPS_LIBPLACEBO_NO_PKG_CONFIG", "1");
    set_env("SYSTEM_DEPS_LIBPLACEBO_SEARCH_NATIVE", search);
    set_env("SYSTEM_DEPS_LIBPLACEBO_INCLUDE", prefix.join("include"));
    set_env("SYSTEM_DEPS_LIBPLACEBO_LIB", lib);
}

/// The prefix `LIBPLACEBO_SOURCE=prefix` must name; there is no default.
fn explicit_prefix() -> PathBuf {
    let prefix = env::var_os("LIBPLACEBO_PREFIX").map_or_else(
        || panic!("LIBPLACEBO_SOURCE=prefix needs LIBPLACEBO_PREFIX to name one"),
        PathBuf::from,
    );
    assert!(
        prefix.is_dir(),
        "LIBPLACEBO_PREFIX points at {}, which is not a directory",
        prefix.display()
    );
    prefix
}

/// Resolves libplacebo through system-deps.
fn probe(link: Link) -> system_deps::Dependencies {
    if link == Link::Static && env::var_os("SYSTEM_DEPS_LIBPLACEBO_LINK").is_none() {
        set_env("SYSTEM_DEPS_LIBPLACEBO_LINK", "static");
    }
    system_deps::Config::new().probe().unwrap_or_else(|error| {
        panic!(
            "system-deps could not resolve libplacebo: {error}\n\
             install the platform's libplacebo development package, or point \
             LIBPLACEBO_PREFIX at an install prefix"
        )
    })
}

// ------------------------------------------------------------------ Linux

fn linux() {
    let source = Source::from_env();
    let link = Link::from_env();

    if source == Source::Prefix {
        use_prefix(&explicit_prefix(), "placebo");
    }

    let deps = probe(link);

    let includes: Vec<PathBuf> = deps.all_include_paths().into_iter().cloned().collect();
    // The public headers include `vulkan/vulkan.h`; pkg-config knows where the
    // distribution keeps it, and clang usually finds it anyway. Bindgen's
    // libclang cannot derive its resource directory on this distro (see
    // `clang_include_dirs`), so only bindgen gets the clang driver's own
    // include directory: the C compilations must not see it, because a GCC
    // `cc` would pick clang's builtin headers (`__has_feature` and friends)
    // over its own and fail on the first `<stddef.h>` that matters.
    let mut bindings_includes = includes.clone();
    bindings_includes.extend(clang_include_dirs());
    let defines = deps.all_defines();

    bindings(&bindings_includes, &defines);
    // Clang compiles the C on Linux too, as it does on Windows (clang-cl):
    // bindgen's libclang and the C compilations then share one set of
    // builtin headers, instead of a GCC `cc` shadowing them (the failure
    // the include split above only works around for GCC).
    shim(&includes, &defines, Some("clang"));
    if feature("libav") {
        // libplacebo's libav glue includes the FFmpeg headers, which the caller
        // is responsible for having (libavcodec-devel or an FFMPEG_DIR-style
        // prefix). system-deps probes them, so a missing one is a clear error
        // instead of 200 lines of clang diagnostics.
        glue(&includes, &defines, "clang");
    }
}

// ---------------------------------------------------------------- Windows

fn windows() {
    let source = Source::from_env();
    let link = Link::from_env();

    if source == Source::Prefix {
        // The name the linker is asked for follows the artefact the prefix
        // holds: a shared build installs the import library meson generates for
        // `libplacebo-<api>.dll`, `libplacebo.lib`, while a static one installs
        // `libplacebo.a` -- `placebo` with the GNU `lib` prefix, which rustc
        // resolves for `static=` by that name. There is no cross-aware
        // pkg-config to read the `.pc`'s `-lplacebo` on this target.
        let lib = if link == Link::Static {
            "placebo"
        } else {
            "libplacebo"
        };
        use_prefix(&explicit_prefix(), lib);
    }

    let deps = probe(link);

    let placebo = deps
        .get_by_name("libplacebo")
        .and_then(|lib| lib.include_paths.first())
        .cloned()
        .unwrap_or_else(|| panic!("libplacebo resolved without an include path"));
    // `vulkan/vulkan.h` is part of libplacebo's public headers, so the Vulkan
    // headers are always needed; FFmpeg's are only reachable behind `libav`.
    let vulkan = prefix("VULKAN_SDK", default_vulkan());
    let splat = prefix("LIBPLACEBO_SPLAT", default_splat());

    let mut includes = vec![placebo, vulkan.join("Include")];
    if feature("libav") {
        includes.push(prefix("FFMPEG_DIR", default_ffmpeg()).join("include"));
    }
    includes.extend(splat_includes(&splat));
    let mut defines = deps.all_defines();
    // A static prefix has no pkg-config `Cflags.private` for system-deps to read
    // (there is no cross-aware pkg-config for the target), so the `-DPL_STATIC`
    // meson puts there is this side's job: without it `PL_API` is
    // `__declspec(dllimport)` and the shim would call through an import table a
    // static archive does not have.
    let static_define: Option<String> = None;
    if link == Link::Static {
        defines.push(("PL_STATIC", &static_define));
    }

    bindings(&includes, &defines);
    shim(&includes, &defines, None);
    if feature("libav") {
        glue(&includes, &defines, "clang-cl");
    }

    if link == Link::Dynamic
        && let Some(prefix) = dll_prefix(&deps)
    {
        copy_dll(&prefix);
    }

    if link == Link::Static {
        // A DLL carries its own imports; an archive does not, and these are the
        // ones the objects reference beyond the CRT. `shlwapi`, `kernel32` and
        // `ntdll` are all `src/log.c`: the path helper, the critical sections
        // and the stack walk. shaderc is the GLSL compiler meson links into the
        // shared build, and dbghelp is loaded by name at run time, so it needs
        // no import library. The C++ runtime arrives through the objects' own
        // `/DEFAULTLIB` directives.
        //
        // `shaderc_combined.lib` lives in the shaderc prefix, which the caller
        // is expected to put on the link search path (the flake passes
        // `-Lnative=...` in `RUSTFLAGS`, the same way the SDK directories get
        // there); the Windows SDK's import libraries are already on it.
        for library in ["shlwapi", "kernel32", "ntdll", "shaderc_combined"] {
            println!("cargo:rustc-link-lib={library}");
        }
    }
}

/// Every include directory the MSVC CRT and the Windows SDK contribute.
///
/// `xwin` writes the Visual Studio / Windows Kits layout on Windows and a
/// flattened `crt/include` + `sdk/include/<part>` tree elsewhere, which is what
/// the Linux cross-check's `--output ~/.cache/xwin` produces. Both work, so the
/// bindings see the same headers clang-cl and lld-link are pointed at.
fn splat_includes(splat: &Path) -> Vec<PathBuf> {
    let msvc = splat.join("VC/Tools/MSVC");
    let kits = splat.join("Windows Kits/10/Include");
    if msvc.is_dir() && kits.is_dir() {
        let msvc = msvc.join(latest(&msvc)).join("include");
        let kits = kits.join(latest(&kits));
        return [
            kits.join("ucrt"),
            kits.join("um"),
            kits.join("shared"),
            msvc,
        ]
        .into();
    }
    let sdk = splat.join("sdk/include");
    [
        splat.join("crt/include"),
        sdk.join("ucrt"),
        sdk.join("um"),
        sdk.join("shared"),
    ]
    .into()
}

/// The install prefix holding the DLL, when it has a `bin` directory.
fn dll_prefix(deps: &system_deps::Dependencies) -> Option<PathBuf> {
    let prefix = deps
        .get_by_name("libplacebo")
        .and_then(|lib| lib.link_paths.first())
        .and_then(|lib| lib.parent())?;
    if prefix.join("bin").is_dir() {
        Some(prefix.to_path_buf())
    } else {
        None
    }
}

/// Copies `libplacebo-<api>.dll` into the profile directory.
///
/// Windows resolves it when the process starts, before `main`, and `cargo run`
/// gives the process the environment it already had, so the executable's own
/// directory is the only place the loader will look.
fn copy_dll(placebo: &Path) {
    let Some(profile) = profile_dir() else {
        println!("cargo:warning=cannot work out the profile directory from OUT_DIR");
        return;
    };
    let Ok(entries) = fs::read_dir(placebo.join("bin")) else {
        return;
    };
    let mut found = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("libplacebo") && name.ends_with(".dll")) {
            continue;
        }
        found = true;
        println!("cargo:rerun-if-changed={}", entry.path().display());
        let destination = profile.join(name.as_ref());
        let fresh = match (entry.metadata(), fs::metadata(&destination)) {
            (Ok(source), Ok(copied)) => match (source.modified(), copied.modified()) {
                (Ok(source), Ok(copied)) => copied >= source,
                _ => false,
            },
            _ => false,
        };
        if fresh {
            continue;
        }
        if let Err(error) = fs::copy(entry.path(), &destination) {
            println!(
                "cargo:warning=could not copy {} to {}: {error}",
                entry.path().display(),
                profile.display()
            );
        }
    }
    if !found {
        println!(
            "cargo:warning=no libplacebo DLL in {}; a static build needs none",
            placebo.join("bin").display()
        );
    }
}

// ------------------------------------------------------------------ shared

/// `pkg-config`'s `-D` flags, which a static libplacebo needs (`PL_STATIC`).
type Defines<'a> = [(&'a str, &'a Option<String>)];

/// Generates the bindings from the installed headers.
fn bindings(includes: &[PathBuf], defines: &Defines<'_>) {
    for dir in includes {
        rerun_on_dir(dir);
    }
    let mut builder = bindgen::Builder::default()
        .header("wrapper.h")
        .allowlist_function("pl_.*")
        .allowlist_type("pl_.*")
        .allowlist_var("pl_.*|PL_.*")
        // Several can be set at once, which a Rust enum cannot hold.
        .bitfield_enum("pl_render_error")
        .default_enum_style(bindgen::EnumVariation::Rust {
            non_exhaustive: true,
        })
        .derive_default(true)
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));
    for dir in includes {
        builder = builder.clang_arg(format!("-I{}", dir.display()));
    }
    for &(name, value) in defines {
        builder = builder.clang_arg(
            value
                .as_ref()
                .map_or_else(|| format!("-D{name}"), |value| format!("-D{name}={value}")),
        );
    }
    builder
        .generate()
        .expect("bindgen could not read libplacebo's headers")
        .write_to_file(out_dir().join("bindings.rs"))
        .expect("could not write bindings.rs");
}

/// Compiles `shim.c`, which turns the versioned `pl_log_create` macro into one
/// symbol that works against any installed libplacebo. `compiler` is the
/// platform's C compiler where the caller names one (clang on Linux, as in
/// `glue`); `None` keeps the cc crate's own detection (Windows, where the
/// environment already routes it to clang-cl).
fn shim(includes: &[PathBuf], defines: &Defines<'_>, compiler: Option<&str>) {
    let mut build = cc::Build::new();
    if let Some(compiler) = compiler {
        build.compiler(compiler);
    }
    build.file("src/shim.c").warnings(false);
    for dir in includes {
        build.include(dir);
    }
    for &(name, value) in defines {
        build.define(name, value.as_deref());
    }
    build.compile("placebo_shim");
}

/// Compiles `libav.c`, which is the only part of libplacebo's libav support that
/// is not `static inline`.
fn glue(includes: &[PathBuf], defines: &Defines<'_>, compiler: &str) {
    let mut build = cc::Build::new();
    build.compiler(compiler).file("src/libav.c").warnings(false);
    for dir in includes {
        build.include(dir);
    }
    for &(name, value) in defines {
        build.define(name, value.as_deref());
    }
    build.compile("placebo_libav");
}

/// clang's own include directory, the one holding `stdbool.h` and friends.
///
/// libclang finds its builtin headers from a resource directory derived from the
/// library's path, and on Fedora that derivation misses: libclang.so.22.1 looks
/// for `clang/22.1.8` while the package installs `clang/22`. Ask the driver
/// instead of guessing.
fn clang_include_dirs() -> Vec<PathBuf> {
    let Ok(output) = Command::new("clang").arg("-print-resource-dir").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let include = dir.join("include");
    if include.is_dir() {
        vec![include]
    } else {
        Vec::new()
    }
}

/// `target/<profile>`, the parent of the `build` directory in `OUT_DIR`.
///
/// Cargo has used both `build/<crate>-<hash>/out` and `build/<crate>/<hash>/out`,
/// so this walks to `build` instead of counting levels.
fn profile_dir() -> Option<PathBuf> {
    let out = out_dir();
    let build = out
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))?;
    build.parent().map(Path::to_path_buf)
}

fn out_dir() -> PathBuf {
    PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set for build scripts"))
}

/// Whether a cargo feature is on, as the build script sees it.
fn feature(name: &str) -> bool {
    let key = format!("CARGO_FEATURE_{}", name.to_uppercase().replace('-', "_"));
    env::var_os(key).is_some()
}

/// A path from `knob`, or `default` when it is not set.
fn prefix(knob: &str, default: PathBuf) -> PathBuf {
    let value = env::var_os(knob).map_or(default, PathBuf::from);
    assert!(
        value.is_dir(),
        "{knob} points at {}, which is not a directory",
        value.display()
    );
    value
}

/// The newest subdirectory of `dir`, which is how the splat versions itself.
fn latest(dir: &Path) -> String {
    let mut versions: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot list {}: {error}", dir.display()))
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    // The splat names its directories by version (`14.44.35207`,
    // `10.0.22621.0`); lexicographic order puts `14.9` after `14.10`.
    versions.sort_by_cached_key(|version| version_key(version));
    versions
        .pop()
        .unwrap_or_else(|| panic!("no versions under {}", dir.display()))
}

/// Numeric components of a version directory name, so `14.10` sorts after
/// `14.9`. Component count is preserved: `14.44.1` > `14.44`.
fn version_key(version: &str) -> Vec<u64> {
    version
        .split(|character: char| !character.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// Rebuilds when a header changes. Bindgen reports the ones it reads, but
/// `libav.c` also pulls in libplacebo's and `FFmpeg`'s, which `cc` does not.
fn rerun_on_dir(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
}

/// Sets an environment variable for the rest of this build script.
fn set_env(key: &str, value: impl AsRef<OsStr>) {
    // SAFETY: build scripts are single-threaded and this runs before the first
    // child process, so no other thread can observe the environment
    // concurrently.
    unsafe { env::set_var(key, value) };
}
