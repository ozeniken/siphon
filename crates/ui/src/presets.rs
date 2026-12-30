//! Video presets: mpv-style `.conf` files that say how libplacebo draws a
//! stream.
//!
//! A preset starts from one of libplacebo's own (`profile=`), and every other
//! line changes one option by mpv's name for it. libplacebo has a parser for
//! its options already, so this module reads mpv's syntax, translates names and
//! the few values that differ, and leaves checking a value to libplacebo.
//!
//! [`Library`] is the folder of them, followed through the system's file change
//! notifications. `notes/video-presets.md` lists the options.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use notify::Watcher as _;
use siphon_shared::settings::PresetRef;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::placebo::Options;

/// The folder of preset files, in the configuration directory.
const PRESETS: &str = "presets";
/// Where mpv users keep their shaders, beside it.
const SHADERS: &str = "shaders";

/// How deep `profile=` may go from file to file, which also ends a loop.
const MAX_DEPTH: usize = 8;

/// One user shader a preset runs.
#[cfg_attr(not(video_backend), allow(dead_code))]
pub struct Shader {
    pub path: PathBuf,
    pub text: Vec<u8>,
    /// `glsl-shader-opts` meant for it, by the shader's parameter name.
    pub parameters: Vec<(String, f32)>,
}

/// A preset ready to draw with.
#[cfg_attr(
    not(video_backend),
    allow(dead_code, reason = "only video is drawn with one")
)]
pub struct Preset {
    pub options: Options,
    /// `target-peak`: the display's peak in nits, where the file overrides it.
    pub target_peak: Option<f32>,
    /// `hdr-reference-white`: what SDR white is on an HDR display, in nits.
    pub reference_white: Option<f32>,
    pub shaders: Vec<Shader>,
    /// Lines that were skipped, and why.
    problems: Vec<String>,
}

impl Preset {
    /// Whether it asks for more than an SDR picture's 203 nits. On a window in
    /// SDR that peak could only darken the picture, so it is left out there.
    pub fn needs_hdr(&self) -> bool {
        self.target_peak.is_some_and(|peak| peak > 203.0)
    }
}

/// One preset in a menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub preset: PresetRef,
    /// The file's `profile-desc`, or empty.
    pub description: String,
}

/// The presets this window can use.
pub struct Library {
    /// `None` in tests, which have no folder.
    directory: Option<PathBuf>,
    /// Counts reloads, for what is shown from here to follow them.
    revision: RwSignal<u64, LocalStorage>,
    entries: RefCell<Vec<Entry>>,
    /// The presets in use, built on first use and dropped on a reload.
    built: RefCell<HashMap<PresetRef, Rc<Preset>>>,
    /// What the GPU made of a preset's shaders, which only the renderer finds
    /// out, and whether there is news in it.
    shader_problems: RefCell<HashMap<PresetRef, Vec<String>>>,
    news: Cell<bool>,
    /// Set by the watcher's thread.
    changed: Arc<AtomicBool>,
    /// The channels whose streams do not get the main preset.
    auxiliary: RefCell<Vec<u64>>,
    /// Whether the window is in HDR, as far as the renderer has said.
    hdr: Cell<Option<bool>>,
    /// Watches for as long as it is held.
    _watcher: Option<notify::RecommendedWatcher>,
}

impl Library {
    /// The presets under `directory`, creating the folders for them.
    pub fn open(directory: PathBuf) -> Self {
        for folder in [PRESETS, SHADERS] {
            if let Err(error) = std::fs::create_dir_all(directory.join(folder)) {
                tracing::warn!(target: "presets", "could not create the {folder} folder: {error}");
            }
        }
        let changed = Arc::new(AtomicBool::new(false));
        let watcher = watch(&directory, Arc::clone(&changed))
            .inspect_err(|error| {
                tracing::warn!(target: "presets", "saved presets need a restart to show: {error}");
            })
            .ok();
        let entries = list(&directory.join(PRESETS));
        Self {
            directory: Some(directory),
            entries: RefCell::new(entries),
            changed,
            _watcher: watcher,
            ..Self::empty()
        }
    }

    /// Only the built-in presets.
    pub fn empty() -> Self {
        Self {
            directory: None,
            revision: RwSignal::new_local(0),
            entries: RefCell::new(built_in()),
            built: RefCell::new(HashMap::new()),
            shader_problems: RefCell::new(HashMap::new()),
            news: Cell::new(false),
            changed: Arc::new(AtomicBool::new(false)),
            auxiliary: RefCell::default(),
            hdr: Cell::new(None),
            _watcher: None,
        }
    }

    /// The folder the files are in.
    pub fn folder(&self) -> Option<PathBuf> {
        Some(self.directory.as_ref()?.join(PRESETS))
    }

    /// Picks up saved files and what the renderer reported. Called every tick;
    /// costs nothing when neither happened.
    pub fn refresh(&self) {
        let changed = self.changed.swap(false, Ordering::Relaxed);
        if changed {
            if let Some(folder) = self.folder() {
                *self.entries.borrow_mut() = list(&folder);
            }
            self.built.borrow_mut().clear();
            self.shader_problems.borrow_mut().clear();
        }
        if self.news.take() || changed {
            self.revision.update(|revision| *revision += 1);
        }
    }

    /// Every preset, the built-in ones first. Follows the folder.
    pub fn entries(&self) -> Vec<Entry> {
        self.revision.get();
        self.entries.borrow().clone()
    }

    /// The lines of a preset that were skipped, and why. Follows the folder.
    pub fn problems(&self, preset: &PresetRef) -> Vec<String> {
        self.revision.get();
        let built = self.get(preset);
        let mut problems = built.problems.clone();
        if built.needs_hdr() && self.hdr.get() == Some(false) {
            problems.push("made for HDR, and this window is not in HDR".to_owned());
        }
        if let Some(shaders) = self.shader_problems.borrow().get(preset) {
            problems.extend_from_slice(shaders);
        }
        problems
    }

    /// The preset to draw with. The same `Rc` until its file changes.
    pub fn get(&self, preset: &PresetRef) -> Rc<Preset> {
        if let Some(built) = self.built.borrow().get(preset) {
            return Rc::clone(built);
        }
        let built = Rc::new(Builder::build(self.directory.as_deref(), preset));
        for problem in &built.problems {
            tracing::warn!(target: "presets", "{}: {problem}", preset.name());
        }
        self.built
            .borrow_mut()
            .insert(preset.clone(), Rc::clone(&built));
        built
    }

    /// Records what became of a preset's shaders on the GPU.
    #[cfg(video_backend)]
    pub fn set_shader_problems(&self, preset: &PresetRef, problems: &[String]) {
        for problem in problems {
            tracing::warn!(target: "presets", "{}: {problem}", preset.name());
        }
        let mut all = self.shader_problems.borrow_mut();
        let old = if problems.is_empty() {
            all.remove(preset)
        } else {
            all.insert(preset.clone(), problems.to_vec())
        };
        if old.unwrap_or_default() != problems {
            self.news.set(true);
        }
    }

    /// Adds what failed while drawing with a preset. Called for every frame that
    /// something is wrong with, so it only takes note of what is new.
    #[cfg(video_backend)]
    pub fn add_shader_problems(&self, preset: &PresetRef, problems: Vec<String>) {
        let mut all = self.shader_problems.borrow_mut();
        let known = all.entry(preset.clone()).or_default();
        for problem in problems {
            if !known.contains(&problem) {
                tracing::warn!(target: "presets", "{}: {problem}", preset.name());
                known.push(problem);
                self.news.set(true);
            }
        }
    }

    /// Whether the window is in HDR, or `None` before its first frame.
    pub fn hdr(&self) -> Option<bool> {
        self.revision.get();
        self.hdr.get()
    }

    /// Says whether the window is in HDR, which some presets need.
    #[cfg(video_backend)]
    pub fn set_hdr(&self, hdr: bool) {
        if self.hdr.replace(Some(hdr)) != Some(hdr) {
            self.news.set(true);
        }
    }

    /// Names the auxiliary streams, which do not get the main preset.
    pub fn set_auxiliary(&self, channels: Vec<u64>) {
        self.auxiliary.replace(channels);
    }

    /// Whether `channel` is a stream that gets the main preset.
    #[cfg(video_backend)]
    pub fn is_main(&self, channel: u64) -> bool {
        !self.auxiliary.borrow().contains(&channel)
    }

    /// Writes a copy of `preset` as a new file, and returns which one it is.
    pub fn duplicate(&self, preset: &PresetRef) -> std::io::Result<PresetRef> {
        let folder = self
            .folder()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        std::fs::create_dir_all(&folder)?;
        let text = match preset {
            PresetRef::File(name) => std::fs::read_to_string(file(&folder, name))?,
            built_in => template(built_in),
        };
        for number in 1..100 {
            let name = if number == 1 {
                format!("{}-copy", preset.name())
            } else {
                format!("{}-copy-{number}", preset.name())
            };
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(file(&folder, &name));
            match created {
                Ok(mut created) => {
                    std::io::Write::write_all(&mut created, text.as_bytes())?;
                    // Listed now, not when the notification arrives.
                    self.changed.store(true, Ordering::Relaxed);
                    self.refresh();
                    return Ok(PresetRef::File(name));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }
}

/// What a copy of a built-in preset starts as.
fn template(preset: &PresetRef) -> String {
    format!(
        "# A Siphon video preset. Options are mpv's: https://mpv.io/manual/master/#video-output-drivers\n\
         # Save this file while a stream plays to see the change.\n\
         profile-desc=\"My preset\"\n\
         profile={}\n\
         \n\
         #scale=ewa_lanczossharp\n\
         #deband=yes\n\
         #glsl-shader=~~/shaders/my-shader.glsl\n",
        preset.name()
    )
}

fn built_in() -> Vec<Entry> {
    PresetRef::BUILT_IN
        .into_iter()
        .map(|preset| Entry {
            preset,
            description: String::new(),
        })
        .collect()
}

/// The path of the preset file called `name`.
fn file(folder: &Path, name: &str) -> PathBuf {
    folder.join(format!("{name}.conf"))
}

/// The built-in presets, then the files in `folder` by name.
fn list(folder: &Path) -> Vec<Entry> {
    let mut files: Vec<Entry> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "conf" {
                return None;
            }
            let name = path.file_stem()?.to_str()?.to_owned();
            let preset = PresetRef::from(name);
            if !matches!(preset, PresetRef::File(_)) {
                tracing::warn!(
                    target: "presets",
                    "{path:?} is not used: {} is a built-in preset's name",
                    preset.name()
                );
                return None;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let description = parse(&text)
                .into_iter()
                .filter_map(|(_, line)| line.ok())
                .find(|(option, _)| option == "profile-desc")
                .map_or_else(String::new, |(_, value)| value);
            Some(Entry {
                preset,
                description,
            })
        })
        .collect();
    files.sort_by(|one, other| one.preset.cmp(&other.preset));
    let mut entries = built_in();
    entries.append(&mut files);
    entries
}

/// Sets `changed` whenever a preset or a shader is written, until the watcher
/// is dropped.
fn watch(directory: &Path, changed: Arc<AtomicBool>) -> notify::Result<notify::RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Reading a file is an event too, and a reload reads all of them.
        if event.is_ok_and(|event| !event.kind.is_access()) {
            changed.store(true, Ordering::Relaxed);
        }
    })?;
    for folder in [PRESETS, SHADERS] {
        watcher.watch(&directory.join(folder), notify::RecursiveMode::Recursive)?;
    }
    Ok(watcher)
}

/// One line that says something: its number, and the option and value or why
/// it cannot be read.
type Line = (usize, Result<(String, String), String>);

/// Reads mpv's configuration syntax.
///
/// Everything from the first `[section]` on is one problem: a section is
/// another profile in mpv, and here every preset is its own file.
fn parse(text: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let reason = "sections are not read, make each one its own preset file".to_owned();
            lines.push((number, Err(reason)));
            break;
        }
        lines.push((number, parse_line(line)));
    }
    lines
}

fn parse_line(line: &str) -> Result<(String, String), String> {
    let line = line.strip_prefix("--").unwrap_or(line);
    let end = line
        .find(|letter: char| !(letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_')))
        .unwrap_or(line.len());
    let (option, rest) = line.split_at(end);
    if option.is_empty() {
        return Err("expected option=value".to_owned());
    }
    let rest = rest.trim_start();
    let (value, rest) = match rest.strip_prefix('=').map(str::trim_start) {
        None => ("", rest),
        Some(value) => match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..]
                .split_once(quote)
                .ok_or("the quote is not closed")?,
            // `%5%value`: the length in bytes, then exactly that much.
            Some('%') => value[1..]
                .split_once('%')
                .and_then(|(length, rest)| rest.split_at_checked(length.parse().ok()?))
                .ok_or("a value that starts with % needs quotes")?,
            _ => (
                value
                    .split_once('#')
                    .map_or(value, |(value, _)| value)
                    .trim_end(),
                "",
            ),
        },
    };
    let rest = rest.trim_start();
    if !rest.is_empty() && !rest.starts_with('#') {
        return Err(format!("unexpected text after the value: {rest}"));
    }
    Ok((option.to_owned(), value.to_owned()))
}

/// mpv's yes or no. An option with no value means yes.
fn flag(value: &str) -> Result<bool, String> {
    match value {
        "yes" | "" => Ok(true),
        "no" => Ok(false),
        _ => Err("expected yes or no".to_owned()),
    }
}

fn number(value: &str, range: std::ops::RangeInclusive<f32>) -> Result<f32, String> {
    value
        .parse()
        .ok()
        .filter(|number| range.contains(number))
        .ok_or_else(|| {
            format!(
                "expected a number from {} to {}",
                range.start(),
                range.end()
            )
        })
}

/// `auto`, or a brightness in nits.
fn nits(value: &str) -> Result<Option<f32>, String> {
    if value == "auto" {
        return Ok(None);
    }
    number(value, 10.0..=10_000.0).map(Some)
}

/// One of mpv's scalers: which filter, and what the file changes about it.
#[derive(Default)]
struct Scaler {
    filter: Option<String>,
    /// By libplacebo's suffix (`radius`, `param1`). Settled at the end, because
    /// a filter's own values replace them and lines come in any order.
    changes: Vec<(&'static str, String)>,
}

/// mpv's scaler names, and libplacebo's prefix for each.
const SCALERS: [(&str, &str); 3] = [
    ("scale", "upscaler"),
    ("dscale", "downscaler"),
    ("cscale", "plane_upscaler"),
];

/// mpv's scaler suffixes, and libplacebo's.
const SCALER_SUFFIXES: [(&str, &str); 9] = [
    ("param1", "param1"),
    ("param2", "param2"),
    ("blur", "blur"),
    ("taper", "taper"),
    ("wparam", "wparam1"),
    ("clamp", "clamp"),
    ("radius", "radius"),
    ("antiring", "antiring"),
    ("window", "window"),
];

/// Options whose values mean the same in both, by mpv's name.
const SAME: [(&str, &str); 26] = [
    ("sigmoid-center", "sigmoid_center"),
    ("sigmoid-slope", "sigmoid_slope"),
    ("deband-iterations", "deband_iterations"),
    ("deband-range", "deband_radius"),
    ("dither-size-fruit", "dither_lut_size"),
    ("hdr-peak-percentile", "peak_percentile"),
    ("hdr-peak-decay-rate", "peak_smoothing_period"),
    ("hdr-scene-threshold-low", "scene_threshold_low"),
    ("hdr-scene-threshold-high", "scene_threshold_high"),
    ("hdr-contrast-recovery", "contrast_recovery"),
    ("hdr-contrast-smoothness", "contrast_smoothness"),
    ("hdr-mastering-clip", "mastering_clip"),
    ("hdr-film-strength", "film_strength"),
    ("tone-mapping-param", "tone_mapping_param"),
    ("tone-mapping-knee-adaptation", "knee_adaptation"),
    ("tone-mapping-knee-minimum", "knee_minimum"),
    ("tone-mapping-knee-maximum", "knee_maximum"),
    ("tone-mapping-knee-default", "knee_default"),
    ("tone-mapping-knee-offset", "knee_offset"),
    ("tone-mapping-slope-tuning", "slope_tuning"),
    ("tone-mapping-slope-offset", "slope_offset"),
    ("tone-mapping-spline-contrast", "spline_contrast"),
    ("tone-mapping-reinhard-contrast", "reinhard_contrast"),
    ("tone-mapping-linear-knee", "linear_knee"),
    ("tone-mapping-exposure", "exposure"),
    ("corner-rounding", "corner_rounding"),
];

/// Switches that are the same in both, by mpv's name.
const SAME_SWITCHES: [(&str, &str); 5] = [
    ("sigmoid-upscaling", "sigmoid"),
    ("deband", "deband"),
    ("temporal-dither", "dither_temporal"),
    ("inverse-tone-mapping", "inverse_tone_mapping"),
    ("allow-delayed-peak-detect", "allow_delayed_peak"),
];

/// A preset being read.
struct Builder<'a> {
    directory: Option<&'a Path>,
    options: Options,
    scalers: [Scaler; 3],
    /// `linear-downscaling` and `linear-upscaling`, one switch in libplacebo.
    linear: [bool; 2],
    /// `dither=error-diffusion`, and the kernel it uses.
    error_diffusion: bool,
    diffusion_kernel: String,
    target_peak: Option<f32>,
    reference_white: Option<f32>,
    shaders: Vec<PathBuf>,
    /// `glsl-shader-opts`, by `parameter` or `shader/parameter`.
    shader_options: Vec<(String, f32)>,
    /// `libplacebo-opts`, which has the last word, as in mpv.
    raw: Vec<(String, String)>,
    /// Options that are not about the picture, or not known here. One problem
    /// between them: a whole `mpv.conf` has dozens.
    other: Vec<String>,
    problems: Vec<String>,
}

impl<'a> Builder<'a> {
    fn build(directory: Option<&'a Path>, preset: &PresetRef) -> Preset {
        let mut builder = Self {
            directory,
            options: Options::new(),
            scalers: Default::default(),
            linear: [true, false],
            error_diffusion: false,
            diffusion_kernel: "sierra-lite".to_owned(),
            target_peak: None,
            reference_white: None,
            shaders: Vec::new(),
            shader_options: Vec::new(),
            raw: Vec::new(),
            other: Vec::new(),
            problems: Vec::new(),
        };
        builder.start(preset, 0);
        builder.finish()
    }

    /// Sets one of libplacebo's own options.
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        if self.options.set(key, value) {
            Ok(())
        } else {
            Err(format!("libplacebo does not take the value {value:?}"))
        }
    }

    /// Starts over from `preset`, `depth` files down.
    fn start(&mut self, preset: &PresetRef, depth: usize) {
        let (base, scale) = match preset {
            PresetRef::Fast => ("fast", "bilinear"),
            PresetRef::Default => ("default", "lanczos"),
            PresetRef::HighQuality => ("high_quality", "ewa_lanczossharp"),
            PresetRef::File(name) => return self.start_file(name, depth),
        };
        let mut result = self.set("preset", base);
        if *preset == PresetRef::Fast {
            // Both cost next to nothing, and without them a small tile
            // shimmers and gradients band.
            result = result
                .and_then(|()| self.set("downscaler", "hermite"))
                .and_then(|()| self.set("dither", "yes"));
        }
        if let Err(problem) = result {
            self.problems.push(problem);
        }
        self.scalers = Default::default();
        self.scalers[0].filter = Some(scale.to_owned());
        self.scalers[1].filter = Some("hermite".to_owned());
    }

    fn start_file(&mut self, name: &str, depth: usize) {
        // A name is not a path: `ui.json` and `profile=` stay in the folder.
        let plain = !name.is_empty() && !name.contains(['/', '\\', ':']);
        let text = match self.directory {
            Some(directory) if plain && depth < MAX_DEPTH => {
                std::fs::read_to_string(file(&directory.join(PRESETS), name))
                    .map_err(|error| error.to_string())
            }
            _ if depth >= MAX_DEPTH => Err("its profile= lines go round in a circle".to_owned()),
            _ => Err("there is no such preset".to_owned()),
        };
        let lines = match text {
            Ok(text) => parse(&text),
            Err(error) => {
                self.start(&PresetRef::Default, depth);
                self.problems
                    .push(format!("{name}.conf was not read, using Default: {error}"));
                return;
            }
        };
        // Lines of a file this one builds on name that file.
        let place = |number: usize| {
            if depth == 0 {
                format!("line {number}")
            } else {
                format!("{name}.conf line {number}")
            }
        };

        // The starting point comes first, wherever in the file it is.
        let base = lines.iter().find_map(|(_, line)| match line {
            Ok((option, value)) if option == "profile" => Some(value.as_str()),
            _ => None,
        });
        // mpv's old name for it, still in many guides.
        let base = match base {
            Some("gpu-hq") => PresetRef::HighQuality,
            Some(base) => PresetRef::from(base.to_owned()),
            None => PresetRef::Default,
        };
        self.start(&base, depth + 1);

        let mut profiles = 0;
        for (number, line) in lines {
            let result = line.and_then(|(option, value)| {
                if option == "profile" {
                    profiles += 1;
                    if profiles > 1 {
                        return Err("only the first profile= is used".to_owned());
                    }
                    return Ok(());
                }
                self.apply(&option, &value)
                    .map_err(|problem| format!("{option}: {problem}"))
            });
            if let Err(problem) = result {
                self.problems.push(format!("{}: {problem}", place(number)));
            }
        }
    }

    /// Applies one line, by mpv's name for the option.
    fn apply(&mut self, option: &str, value: &str) -> Result<(), String> {
        // `no-deband` is `deband=no`.
        if value.is_empty()
            && let Some(option) = option.strip_prefix("no-")
        {
            return self.apply(option, "no");
        }
        if let Some((_, key)) = SAME.iter().find(|(name, _)| *name == option) {
            return self.set(key, value);
        }
        if let Some((_, key)) = SAME_SWITCHES.iter().find(|(name, _)| *name == option) {
            return self.set(key, if flag(value)? { "yes" } else { "no" });
        }
        for (index, (name, prefix)) in SCALERS.into_iter().enumerate() {
            if option == name {
                return self.scaler(index, prefix, value);
            }
            let Some(suffix) = option
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('-'))
            else {
                continue;
            };
            if let Some((_, suffix)) = SCALER_SUFFIXES.iter().find(|(name, _)| *name == suffix) {
                // Checked here for the line number, settled in `finish`.
                self.set(&format!("{prefix}_{suffix}"), value)?;
                self.scalers[index].changes.push((suffix, value.to_owned()));
                return Ok(());
            }
        }
        self.apply_translated(option, value)
    }

    /// The options that take more than another name.
    fn apply_translated(&mut self, option: &str, value: &str) -> Result<(), String> {
        match option {
            "profile-desc" => Ok(()),
            "correct-downscaling" => {
                let skip = if flag(value)? { "no" } else { "yes" };
                self.set("skip_anti_aliasing", skip)
            }
            "linear-downscaling" | "linear-upscaling" => {
                self.linear[usize::from(option == "linear-upscaling")] = flag(value)?;
                let disable = if self.linear == [false; 2] {
                    "yes"
                } else {
                    "no"
                };
                self.set("disable_linear_scaling", disable)
            }
            // mpv's own renderer had these on a scale of its own, and kept it.
            "deband-threshold" => {
                let threshold = number(value, 0.0..=4096.0)? / 16.384;
                self.set("deband_threshold", &threshold.to_string())
            }
            "deband-grain" => {
                let grain = number(value, 0.0..=4096.0)? / 8.192;
                self.set("deband_grain", &grain.to_string())
            }
            "dither" => {
                let method = match value {
                    "no" => None,
                    "fruit" | "error-diffusion" => Some("blue"),
                    "ordered" => Some("ordered"),
                    _ => return Err("expected fruit, ordered, error-diffusion or no".to_owned()),
                };
                self.error_diffusion = value == "error-diffusion";
                self.set("dither", if method.is_some() { "yes" } else { "no" })?;
                method.map_or(Ok(()), |method| self.set("dither_method", method))
            }
            "dither-depth" => match value {
                "no" => self.apply("dither", "no"),
                "auto" => Ok(()),
                _ => Err("only auto and no work here, the depth is the display's".to_owned()),
            },
            "error-diffusion" => {
                // Checked here for the line number, settled in `finish`.
                self.set("error_diffusion", value)?;
                value.clone_into(&mut self.diffusion_kernel);
                Ok(())
            }
            "tone-mapping" => {
                let function = match value {
                    "auto" => "spline",
                    "bt.2390" => "bt2390",
                    "bt.2446a" => "bt2446a",
                    other => other,
                };
                self.set("tone_mapping", function)
            }
            "gamut-mapping-mode" => {
                let mapping = match value {
                    "auto" => "perceptual",
                    "warn" => "highlight",
                    other => other,
                };
                self.set("gamut_mapping", mapping)
            }
            "hdr-compute-peak" => {
                let detect = value == "auto" || flag(value)?;
                self.set("peak_detect", if detect { "yes" } else { "no" })
            }
            "target-peak" => {
                self.target_peak = nits(value)?;
                Ok(())
            }
            "hdr-reference-white" => {
                self.reference_white = nits(value)?;
                Ok(())
            }
            "brightness" | "contrast" | "saturation" | "gamma" | "hue" => {
                let part = number(value, -100.0..=100.0)? / 100.0;
                let value = match option {
                    "brightness" => part,
                    "hue" => part * std::f32::consts::PI,
                    "gamma" => 8.0_f32.powf(part),
                    _ => 1.0 + part,
                };
                self.set(option, &value.to_string())
            }
            "glsl-shader"
            | "glsl-shaders"
            | "glsl-shaders-append"
            | "glsl-shaders-set"
            | "glsl-shaders-clr" => self.add_shaders(option, value),
            "glsl-shader-opts" | "glsl-shader-opts-append" => {
                for pair in value.split(',').filter(|pair| !pair.is_empty()) {
                    let (name, value) = pair.split_once('=').ok_or("expected name=value")?;
                    let value = value
                        .parse()
                        .map_err(|_| format!("{name} needs a number, not {value:?}"))?;
                    self.shader_options.push((name.to_owned(), value));
                }
                Ok(())
            }
            "libplacebo-opts" => {
                for pair in value.split(',').filter(|pair| !pair.is_empty()) {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, "yes"));
                    self.set(key, value)
                        .map_err(|_| format!("libplacebo does not take {pair:?}"))?;
                    self.raw.push((key.to_owned(), value.to_owned()));
                }
                Ok(())
            }
            _ => {
                let option = option.to_owned();
                if !self.other.contains(&option) {
                    self.other.push(option);
                }
                Ok(())
            }
        }
    }

    fn scaler(&mut self, index: usize, prefix: &str, value: &str) -> Result<(), String> {
        let filter = match value {
            "" => "none",
            "bicubic_fast" => "bicubic",
            other => other,
        };
        if self.set(prefix, filter).is_err() {
            // mpv also takes the name of a bare filter function here.
            self.set(&format!("{prefix}_kernel"), filter)
                .map_err(|_| format!("there is no filter called {value:?}"))?;
        }
        self.scalers[index].filter = (!value.is_empty()).then(|| filter.to_owned());
        Ok(())
    }

    fn add_shaders(&mut self, option: &str, value: &str) -> Result<(), String> {
        // mpv separates a list the way the system separates `PATH`.
        let separator = if cfg!(windows) { ';' } else { ':' };
        let list = matches!(option, "glsl-shaders" | "glsl-shaders-set");
        if list || option == "glsl-shaders-clr" {
            self.shaders.clear();
        }
        let paths: Vec<&str> = if list {
            value.split(separator).collect()
        } else {
            vec![value]
        };
        for path in paths.into_iter().filter(|path| !path.is_empty()) {
            let directory = self.directory.ok_or("there is no configuration folder")?;
            let path = if let Some(rest) = path.strip_prefix("~~/") {
                directory.join(rest)
            } else if let Some(rest) = path.strip_prefix("~/") {
                dirs::home_dir()
                    .ok_or("there is no home folder")?
                    .join(rest)
            } else {
                directory.join(path)
            };
            if !path.is_file() {
                return Err(format!("{} is not there", path.display()));
            }
            self.shaders.push(path);
        }
        Ok(())
    }

    /// Settles what depends on more than one line.
    fn finish(mut self) -> Preset {
        let scale = self.scalers[0].filter.clone();
        for ((_, prefix), scaler) in SCALERS.into_iter().zip(&self.scalers) {
            // `cscale` is drawn with `scale` unless the file says otherwise,
            // and changes made to it alone are made to `scale`'s filter.
            let filter = match (&scaler.filter, &scale) {
                (Some(filter), _) => filter,
                (None, Some(scale)) if !scaler.changes.is_empty() => scale,
                _ => "none",
            };
            self.settle_scaler(prefix, filter, &scaler.changes);
        }
        let kernel = if self.error_diffusion {
            self.diffusion_kernel.as_str()
        } else {
            "none"
        };
        let _ = self.options.set("error_diffusion", kernel);
        for (key, value) in &self.raw {
            let _ = self.options.set(key, value);
        }

        if !self.other.is_empty() {
            self.problems.push(format!(
                "skipped, not picture options Siphon has: {}",
                self.other.join(", ")
            ));
        }

        let mut shaders = Vec::new();
        for path in self.shaders {
            let text = match std::fs::read(&path) {
                Ok(text) => text,
                Err(error) => {
                    self.problems.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let parameters = self
                .shader_options
                .iter()
                .filter_map(|(name, value)| match name.split_once('/') {
                    Some((shader, name)) => (shader == stem).then(|| (name.to_owned(), *value)),
                    None => Some((name.clone(), *value)),
                })
                .collect();
            shaders.push(Shader {
                path,
                text,
                parameters,
            });
        }
        Preset {
            options: self.options,
            target_peak: self.target_peak,
            reference_white: self.reference_white,
            shaders,
            problems: self.problems,
        }
    }

    /// Everything here was accepted line by line, so nothing is reported again.
    fn settle_scaler(&self, prefix: &str, filter: &str, changes: &[(&'static str, String)]) {
        // These are sampled by the GPU itself and have nothing to change, which
        // is how mpv has them too.
        let fixed = ["none", "bilinear", "nearest", "oversample"];
        if (fixed.contains(&filter) || changes.is_empty()) && self.options.set(prefix, filter) {
            return;
        }
        // A filter's own values replace whatever a line set before it.
        if !self.options.set(&format!("{prefix}_preset"), filter) {
            let _ = self.options.set(&format!("{prefix}_preset"), "none");
            let _ = self.options.set(&format!("{prefix}_kernel"), filter);
        }
        for (suffix, value) in changes {
            let _ = self.options.set(&format!("{prefix}_{suffix}"), value);
        }
        let _ = self.options.set(prefix, "custom");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own, removed when the test is done with it.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("siphon-presets-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(folder.join(PRESETS)).expect("create");
            std::fs::create_dir_all(folder.join(SHADERS)).expect("create");
            Self(folder)
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(file(&self.0.join(PRESETS), name), text).expect("write");
        }

        fn build(&self, name: &str) -> Preset {
            Builder::build(Some(&self.0), &PresetRef::from(name.to_owned()))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Builds one file's text.
    fn build(name: &str, text: &str) -> Preset {
        let folder = Folder::new(name);
        folder.write("test", text);
        folder.build("test")
    }

    #[track_caller]
    fn check(preset: &Preset, expected: &[(&str, &str)]) {
        for (key, value) in expected {
            let set = preset.options.get(key).expect("a libplacebo option");
            match (set.parse::<f32>(), value.parse::<f32>()) {
                (Ok(set), Ok(value)) => {
                    assert!((set - value).abs() < 0.001, "{key} is {set}, not {value}");
                }
                _ => assert_eq!(set, *value, "{key}"),
            }
        }
    }

    #[test]
    fn the_syntax_is_mpvs() {
        let text = "\u{feff}# a comment\n\
                    scale=lanczos  # and one after a value\n\
                    \r\n\
                    profile-desc=\"Sharp # not a comment\" # a comment\n\
                    --deband\n\
                    tone-mapping = 'bt.2446a'\n\
                    glsl-shader=%6%a#b.gl\n\
                    =what\n\
                    title=\"open\n\
                    [video]\n\
                    scale=bilinear\n";
        let line = |option: &str, value: &str| Ok((option.to_owned(), value.to_owned()));
        let lines = parse(text);
        assert_eq!(lines[0], (2, line("scale", "lanczos")));
        assert_eq!(lines[1], (4, line("profile-desc", "Sharp # not a comment")));
        assert_eq!(lines[2], (5, line("deband", "")));
        assert_eq!(lines[3], (6, line("tone-mapping", "bt.2446a")));
        assert_eq!(lines[4], (7, line("glsl-shader", "a#b.gl")));
        assert!(matches!(lines[5], (8, Err(_))));
        assert!(matches!(lines[6], (9, Err(_))));
        assert!(matches!(lines[7], (10, Err(_))), "a section ends the file");
        assert_eq!(lines.len(), 8);
    }

    #[test]
    fn the_built_in_presets_are_libplacebos() {
        let build = |preset| {
            let preset = Builder::build(None, &preset);
            assert_eq!(preset.problems, Vec::<String>::new());
            preset
        };
        check(
            &build(PresetRef::Fast),
            &[
                ("upscaler", "bilinear"),
                ("downscaler", "hermite"),
                ("dither", "yes"),
                ("deband", "no"),
                ("peak_detect", "no"),
            ],
        );
        check(
            &build(PresetRef::Default),
            &[
                ("upscaler", "lanczos"),
                ("downscaler", "hermite"),
                ("plane_upscaler", "none"),
                ("sigmoid", "yes"),
                ("dither", "yes"),
                ("deband", "no"),
                ("peak_detect", "yes"),
                ("error_diffusion", "none"),
            ],
        );
        check(
            &build(PresetRef::HighQuality),
            &[
                ("upscaler", "ewa_lanczossharp"),
                ("deband", "yes"),
                ("contrast_recovery", "0.3"),
            ],
        );
    }

    #[test]
    fn mpvs_values_are_converted() {
        let preset = build(
            "values",
            "deband=yes\n\
             deband-threshold=48\n\
             deband-grain=32\n\
             deband-range=16\n\
             tone-mapping=bt.2390\n\
             gamut-mapping-mode=warn\n\
             brightness=50\n\
             contrast=-100\n\
             gamma=100\n\
             no-sigmoid-upscaling\n\
             correct-downscaling=no\n\
             linear-downscaling=no\n\
             dither=error-diffusion\n\
             error-diffusion=floyd-steinberg\n\
             hdr-reference-white=auto\n\
             libplacebo-opts=lut3d_tricubic=yes,cones=l,upscaler=nearest\n",
        );
        assert_eq!(preset.problems, Vec::<String>::new());
        assert_eq!(preset.reference_white, None);
        check(
            &preset,
            &[
                ("deband_threshold", "2.9297"),
                ("deband_grain", "3.90625"),
                ("deband_radius", "16"),
                ("tone_mapping", "bt2390"),
                ("gamut_mapping", "highlight"),
                ("brightness", "0.5"),
                ("contrast", "0"),
                ("gamma", "8"),
                ("sigmoid", "no"),
                ("skip_anti_aliasing", "yes"),
                ("disable_linear_scaling", "yes"),
                ("dither", "yes"),
                ("error_diffusion", "floyd-steinberg"),
                ("lut3d_tricubic", "yes"),
                ("cones", "l"),
                ("upscaler", "nearest"),
            ],
        );
    }

    #[test]
    fn a_scaler_keeps_its_changes_in_any_order() {
        let preset = build(
            "scalers",
            "scale-antiring=0.6\n\
             scale-radius=4\n\
             scale=ewa_lanczos\n\
             cscale-blur=0.9\n\
             dscale=mitchell\n\
             error-diffusion=floyd-steinberg\n",
        );
        assert_eq!(preset.problems, Vec::<String>::new());
        check(
            &preset,
            &[
                ("upscaler", "custom"),
                ("upscaler_kernel", "jinc"),
                ("upscaler_antiring", "0.6"),
                ("upscaler_radius", "4"),
                ("plane_upscaler", "custom"),
                ("plane_upscaler_kernel", "jinc"),
                ("plane_upscaler_blur", "0.9"),
                ("downscaler", "mitchell"),
                // A kernel alone does not turn error diffusion on.
                ("error_diffusion", "none"),
            ],
        );
    }

    #[test]
    fn a_bad_line_is_reported_and_the_rest_applies() {
        let preset = build(
            "mistakes",
            "scale=lanczoss\n\
             deband-iterations=99\n\
             deband=maybe\n\
             target-peak=5\n\
             glsl-shader=~~/shaders/gone.glsl\n\
             hwdec=auto\n\
             vo=gpu-next\n\
             tone-mapping=hable\n",
        );
        let at = |line: &str| {
            preset
                .problems
                .iter()
                .any(|problem| problem.starts_with(&format!("line {line}: ")))
        };
        assert!(["1", "2", "3", "4", "5"].into_iter().all(at));
        assert_eq!(preset.problems.len(), 6, "{:?}", preset.problems);
        assert!(preset.problems[5].ends_with(": hwdec, vo"));
        check(
            &preset,
            &[("upscaler", "lanczos"), ("tone_mapping", "hable")],
        );
        assert!(preset.shaders.is_empty());
    }

    /// Ozen's own mpv setup: the picture lines of the file, and what its
    /// script sets to show SDR as HDR.
    #[test]
    fn an_mpv_conf_can_be_pasted_whole() {
        let preset = build(
            "pasted",
            "osd-font=\"Segoe UI Semibold\"\t\t# UI font\n\
             title=\"${filename}\"\t\t# customise as desired\n\
             ytdl-format=bestvideo[format_note!*=AI-upscaled]+bestaudio/best\n\
             vo=gpu-next\n\
             \t\n\
             cscale=ewa_lanczossharp\n\
             dscale=mitchell\n\
             vf=@vsr:!d3d11vpp=scale=2:scaling-mode=nvidia\n\
             tone-mapping=bt.2446a\n\
             hdr-compute-peak=yes\n\
             gamut-mapping-mode=perceptual\n\
             inverse-tone-mapping=yes\n\
             target-peak=600\n\
             hdr-reference-white=320\n\
             [video]\n\
             profile-cond=video_codec and (container_fps > 1)\n",
        );
        assert_eq!(preset.problems.len(), 2, "{:?}", preset.problems);
        assert!(preset.problems[0].starts_with("line 15: "));
        assert!(preset.problems[1].ends_with(": osd-font, title, ytdl-format, vo, vf"));
        assert_eq!(preset.target_peak, Some(600.0));
        assert_eq!(preset.reference_white, Some(320.0));
        check(
            &preset,
            &[
                ("upscaler", "lanczos"),
                ("plane_upscaler", "ewa_lanczossharp"),
                ("downscaler", "mitchell"),
                ("tone_mapping", "bt2446a"),
                ("inverse_tone_mapping", "yes"),
                ("peak_detect", "yes"),
                ("gamut_mapping", "perceptual"),
            ],
        );
    }

    #[test]
    fn a_preset_builds_on_another() {
        let folder = Folder::new("chain");
        folder.write(
            "base",
            "profile=high-quality\ndeband=no\nnonsense=1\nscale=\"\n",
        );
        folder.write("top", "tone-mapping=hable\nprofile=base\nprofile=fast\n");
        let preset = folder.build("top");
        check(
            &preset,
            &[
                ("upscaler", "ewa_lanczossharp"),
                ("deband", "no"),
                ("tone_mapping", "hable"),
            ],
        );
        assert_eq!(preset.problems.len(), 3, "{:?}", preset.problems);
        assert!(preset.problems[0].starts_with("base.conf line 4: "));
        assert!(preset.problems[1].starts_with("line 3: "));

        folder.write("loop", "profile=loop\n");
        for missing in ["loop", "gone", "../base"] {
            let preset = folder.build(missing);
            check(&preset, &[("upscaler", "lanczos")]);
            assert_eq!(preset.problems.len(), 1, "{:?}", preset.problems);
        }
    }

    #[test]
    fn shader_options_reach_the_shader_they_name() {
        let folder = Folder::new("shaders");
        std::fs::write(folder.0.join(SHADERS).join("one.glsl"), "//").expect("write");
        std::fs::write(folder.0.join(SHADERS).join("two.glsl"), "//").expect("write");
        folder.write(
            "test",
            "glsl-shader=~~/shaders/one.glsl\n\
             glsl-shader=shaders/two.glsl\n\
             glsl-shader-opts=strength=0.5,two/size=3\n",
        );
        let preset = folder.build("test");
        assert_eq!(preset.problems, Vec::<String>::new());
        let strength = ("strength".to_owned(), 0.5);
        assert_eq!(preset.shaders.len(), 2);
        assert_eq!(preset.shaders[0].parameters, vec![strength.clone()]);
        assert_eq!(
            preset.shaders[1].parameters,
            vec![strength, ("size".to_owned(), 3.0)]
        );
    }

    #[test]
    fn a_saved_file_is_picked_up() {
        let folder = Folder::new("library");
        folder.write("fast", "scale=nearest\n");
        folder.write(
            "sharp",
            "profile-desc=For a big screen\nscale=ewa_lanczos\n",
        );
        let library = Library::open(folder.0.clone());
        let sharp = PresetRef::File("sharp".to_owned());
        let entries = library.entries.borrow().clone();
        assert_eq!(entries.len(), 4, "a built-in preset's name is not a file's");
        assert_eq!(entries[3].preset, sharp);
        assert_eq!(entries[3].description, "For a big screen");

        let before = library.get(&sharp);
        assert!(Rc::ptr_eq(&before, &library.get(&sharp)));
        folder.write("sharp", "scale=nearest\n");
        let saved = std::time::Instant::now();
        while Rc::ptr_eq(&before, &library.get(&sharp)) {
            assert!(saved.elapsed().as_secs() < 10, "the change was not noticed");
            std::thread::sleep(std::time::Duration::from_millis(10));
            library.refresh();
        }
        check(&library.get(&sharp), &[("upscaler", "nearest")]);

        let copy = library.duplicate(&sharp).expect("copy");
        assert_eq!(copy, PresetRef::File("sharp-copy".to_owned()));
        check(&library.get(&copy), &[("upscaler", "nearest")]);
        let copy = library.duplicate(&PresetRef::HighQuality).expect("copy");
        assert_eq!(copy.name(), "high-quality-copy");
        check(&library.get(&copy), &[("upscaler", "ewa_lanczossharp")]);
        assert_eq!(library.get(&copy).problems, Vec::<String>::new());
    }

    /// A shader that fails on every frame is one problem, and it goes away when
    /// the preset is loaded again.
    #[cfg(video_backend)]
    #[test]
    fn a_failing_shader_is_reported_once() {
        let library = Library::empty();
        let preset = PresetRef::from("mine".to_owned());
        for _ in 0..3 {
            library.add_shader_problems(&preset, vec!["it failed".to_owned()]);
        }
        let shaders = || library.shader_problems.borrow().get(&preset).cloned();
        assert_eq!(shaders(), Some(vec!["it failed".to_owned()]));
        library.set_shader_problems(&preset, &[]);
        assert_eq!(shaders(), None);
    }

    #[cfg(video_backend)]
    #[test]
    fn a_preset_for_hdr_says_so_in_sdr() {
        let folder = Folder::new("hdr");
        folder.write("bright", "target-peak=600\n");
        folder.write("dim", "target-peak=100\n");
        let library = Library::open(folder.0.clone());
        let problems = |name: &str| library.problems(&PresetRef::from(name.to_owned())).len();
        assert_eq!((library.hdr(), problems("bright")), (None, 0));
        library.set_hdr(true);
        assert_eq!((problems("bright"), problems("dim")), (0, 0));
        library.set_hdr(false);
        assert_eq!((problems("bright"), problems("dim")), (1, 0));
    }
}
