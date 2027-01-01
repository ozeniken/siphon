//! A real window without a screen, for tests: the real layout, scrolling and
//! input, and a renderer that draws nothing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use accesskit::Affine;
use accesskit::Node;
use accesskit::NodeId;
use zgui::app::App;
use zgui::atlas::SinkError;
use zgui::atlas::TextureFormat;
use zgui::atlas::TextureId;
use zgui::atlas::TextureSink;
use zgui::bits::DamageSet;
use zgui::geom::Css;
use zgui::geom::CssPx;
use zgui::geom::Device;
use zgui::geom::DevicePx;
use zgui::geom::Point;
use zgui::geom::Rect;
use zgui::geom::Size;
use zgui::platform::AppHandler;
use zgui::platform::FullscreenMode;
use zgui::platform::Surface;
use zgui::platform::SurfaceEvent;
use zgui::prelude::*;
use zgui::render::ExternalTexture;
use zgui::render::FrameOutcome;
use zgui::render::FrameStats;
use zgui::render::MemoryReport;
use zgui::render::RenderCapabilities;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::render::TextureHandle;
use zgui::scene::Scene;
use zgui::vocab::Key;
use zgui::vocab::KeyEvent;
use zgui::vocab::KeyLocation;
use zgui::vocab::KeyState;
use zgui::vocab::Modifiers;
use zgui::vocab::PhysicalKey;
use zgui::vocab::PointerAction;
use zgui::vocab::PointerEvent;
use zgui::vocab::Timestamp;
use zgui_platform_headless::Harness;

struct Nowhere {
    target: Option<RenderTarget>,
    textures: u64,
}

impl TextureSink for Nowhere {
    fn create_texture(
        &mut self,
        _: TextureId,
        _: Size<i32, Device>,
        _: TextureFormat,
    ) -> Result<(), SinkError> {
        Ok(())
    }

    fn write_texture(
        &mut self,
        _: TextureId,
        _: Rect<i32, Device>,
        _: TextureFormat,
        _: &[u8],
    ) -> Result<(), SinkError> {
        Ok(())
    }

    fn destroy_texture(&mut self, _: TextureId) {}
}

impl Renderer for Nowhere {
    fn capabilities(&self) -> RenderCapabilities {
        RenderCapabilities::MINIMAL
    }

    fn configure(&mut self, target: RenderTarget) {
        self.target = Some(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.target
    }

    fn draw(&mut self, _: &Scene, _: &DamageSet) -> FrameOutcome {
        FrameOutcome::Presented(FrameStats::default())
    }

    fn register_external(&mut self, _: ExternalTexture) -> TextureHandle {
        self.textures += 1;
        TextureHandle(self.textures)
    }

    fn release_external(&mut self, _: TextureHandle) {}

    fn memory(&self) -> MemoryReport {
        MemoryReport::ZERO
    }

    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self
    }
}

/// Opens `app` in a window without a screen, at a size in CSS pixels.
pub(super) fn window<V: IntoView>(
    app: App,
    (width, height): (f32, f32),
    scale: f64,
    view: impl FnMut() -> V + 'static,
) -> Harness<Box<dyn AppHandler>> {
    let mut built: Option<Box<dyn AppHandler>> = None;
    app.with_size(width, height)
        .with_renderer(Box::new(|_: &Arc<dyn Surface>, target| {
            Ok(Box::new(Nowhere {
                target: Some(target),
                textures: 0,
            }))
        }))
        .into_handler(view)
        .expect("the window builds")
        .drive(|app| {
            built = Some(app);
            Ok(())
        })
        .expect("the window is handed over");
    let mut harness = Harness::new(built.expect("a window"));
    harness.deliver_to_first(SurfaceEvent::ScaleFactorChanged {
        scale_factor: scale,
        size: Size::new(DevicePx(width), DevicePx(height)),
    });
    harness
}

/// An open window, and what a screen reader would be told of it.
pub(super) struct Screen {
    harness: Harness<Box<dyn AppHandler>>,
    nodes: HashMap<NodeId, Node>,
    root: Option<NodeId>,
    at: Point<CssPx, Css>,
    size: Size<DevicePx, Device>,
    full: Option<FullscreenMode>,
}

impl Screen {
    /// Opens `app` at a size in CSS pixels.
    pub(super) fn open<V: IntoView>(
        app: App,
        (width, height): (f32, f32),
        view: impl FnMut() -> V + 'static,
    ) -> Self {
        let mut screen = Self {
            harness: window(app, (width, height), 1.0, view),
            nodes: HashMap::new(),
            root: None,
            at: Point::new(CssPx(0.0), CssPx(0.0)),
            size: Size::new(DevicePx(width), DevicePx(height)),
            full: None,
        };
        screen.settle();
        screen
    }

    /// Runs a few frames, and not until nothing is left to do: an animation may go on
    /// for as long as the window is open.
    pub(super) fn settle(&mut self) {
        self.frames(8);
        // Full screen is a larger window.
        let surfaces = self.harness.platform().offscreens();
        let full = surfaces.first().and_then(|surface| surface.fullscreen());
        if full != self.full {
            self.full = full;
            let size = if full.is_some() {
                Size::new(DevicePx(1920.0), DevicePx(1080.0))
            } else {
                self.size
            };
            self.harness.deliver_to_first(SurfaceEvent::Resized(size));
            self.frames(8);
        }
        self.listen();
    }

    fn frames(&mut self, count: usize) {
        for _ in 0..count {
            self.harness.advance(Duration::from_micros(16_667));
            self.harness.pump();
        }
    }

    /// Lets three seconds pass.
    pub(super) fn rest(&mut self) {
        self.frames(180);
        self.settle();
    }

    /// Takes what was published for screen readers since the last time.
    fn listen(&mut self) {
        for surface in self.harness.platform().offscreens() {
            for update in surface.take_a11y_log() {
                self.nodes.extend(update.nodes);
                if let Some(tree) = update.tree {
                    self.root = Some(tree.root);
                }
            }
        }
    }

    /// The middle of the first thing that shows and is called `label`, in CSS pixels.
    /// ZGUI can report an old place for what moved with a box around it, such as the
    /// whole page in full screen.
    pub(super) fn find(&self, label: &str) -> Option<(f32, f32)> {
        let root = self.root?;
        let mut left = vec![(root, Affine::IDENTITY)];
        while let Some((id, above)) = left.pop() {
            let Some(node) = self.nodes.get(&id).filter(|node| !node.is_hidden()) else {
                continue;
            };
            // The root's transform is the scale of the display.
            let here = match node.transform() {
                Some(own) if id != root => above * *own,
                _ => above,
            };
            if node.label() == Some(label) {
                let area = here.transform_rect_bbox(node.bounds()?);
                #[expect(clippy::cast_possible_truncation, reason = "a place in a small window")]
                let middle = (
                    f64::midpoint(area.x0, area.x1) as f32,
                    f64::midpoint(area.y0, area.y1) as f32,
                );
                return Some(middle);
            }
            left.extend(node.children().iter().rev().map(|child| (*child, here)));
        }
        None
    }

    /// Clicks what is called `label`.
    pub(super) fn click(&mut self, label: &str) {
        let at = self
            .find(label)
            .unwrap_or_else(|| panic!("nothing is called {label:?}"));
        self.point(at);
        self.press(PointerButton::Primary);
        self.release(PointerButton::Primary);
    }

    fn pointer(&mut self, action: PointerAction, button: Option<PointerButton>) {
        let mut event = PointerEvent::mouse(self.at);
        event.button = button;
        self.harness.deliver_to_first(SurfaceEvent::Pointer {
            action,
            event,
            modifiers: Modifiers::NONE,
            timestamp: Timestamp::ORIGIN,
        });
    }

    /// Moves the pointer to a point in CSS pixels.
    pub(super) fn point(&mut self, at: (f32, f32)) {
        self.move_to(at);
        self.settle();
    }

    /// The same, without a frame after it.
    pub(super) fn move_to(&mut self, (x, y): (f32, f32)) {
        self.at = Point::new(CssPx(x), CssPx(y));
        self.pointer(PointerAction::Moved, None);
    }

    pub(super) fn press(&mut self, button: PointerButton) {
        self.pointer(PointerAction::Pressed, Some(button));
        self.settle();
    }

    pub(super) fn release(&mut self, button: PointerButton) {
        self.pointer(PointerAction::Released, Some(button));
        self.settle();
    }

    /// Presses and lets go of a key. An uppercase letter is one with Shift.
    pub(super) fn key(&mut self, key: &Key) {
        let shift = matches!(key, Key::Character(key) if key.chars().any(char::is_uppercase));
        let modifiers = if shift {
            Modifiers::SHIFT
        } else {
            Modifiers::NONE
        };
        for state in [KeyState::Pressed, KeyState::Released] {
            self.harness.deliver_to_first(SurfaceEvent::Key {
                state,
                event: KeyEvent {
                    key: key.clone(),
                    key_without_modifiers: key.clone(),
                    physical: PhysicalKey::Unidentified(0),
                    location: KeyLocation::Standard,
                    repeat: false,
                },
                modifiers,
                timestamp: Timestamp::ORIGIN,
            });
        }
        self.settle();
    }
}
