//! The list in a real window without a screen: the real layout, scrolling and
//! input, and a renderer that draws nothing.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use zgui::atlas::SinkError;
use zgui::atlas::TextureFormat;
use zgui::atlas::TextureId;
use zgui::atlas::TextureSink;
use zgui::bits::DamageSet;
use zgui::geom::CssPx;
use zgui::geom::Device;
use zgui::geom::Rect;
use zgui::geom::Size;
use zgui::platform::AppHandler;
use zgui::platform::Surface;
use zgui::platform::SurfaceEvent;
use zgui::render::ExternalTexture;
use zgui::render::FrameOutcome;
use zgui::render::FrameStats;
use zgui::render::MemoryReport;
use zgui::render::RenderCapabilities;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::render::TextureHandle;
use zgui::scene::Scene;
use zgui::vocab::Modifiers;
use zgui::vocab::PointerId;
use zgui::vocab::PointerKind;
use zgui::vocab::ScrollPhase;
use zgui::vocab::Timestamp;
use zgui::vocab::WheelEvent;
use zgui_platform_headless::Harness;

use super::*;

/// How many rows the daemon's ring holds, so that each new one drops one.
const ROWS: u32 = 200;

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

/// A row: its number, how tall it is in CSS pixels, and how often it changed.
type Line = (u32, f32, u32);

/// Heights with fractions, as text has them.
fn line(number: u32) -> Line {
    let heights = [26.0, 26.0, 40.4, 26.0, 60.7, 33.3];
    (number, heights[number as usize % heights.len()], 0)
}

#[derive(Clone, Copy)]
struct Handles {
    lines: RwSignal<Vec<Line>, LocalStorage>,
    of: RwSignal<Option<u64>, LocalStorage>,
    following: RwSignal<bool, LocalStorage>,
    away: RwSignal<bool, LocalStorage>,
    port: NodeRef,
    /// The element in the middle of every row.
    marks: StoredValue<HashMap<u32, NodeRef>, LocalStorage>,
}

thread_local! {
    static HANDLES: RefCell<Option<Handles>> = const { RefCell::new(None) };
}

fn chat() -> impl IntoView {
    let handles = Handles {
        lines: RwSignal::new_local((0..ROWS).map(line).collect()),
        of: RwSignal::new_local(Some(1)),
        following: RwSignal::new_local(true),
        away: RwSignal::new_local(false),
        port: NodeRef::new(),
        marks: StoredValue::new_local(HashMap::new()),
    };
    HANDLES.set(Some(handles));
    let row = move |(number, height, _): Line| {
        let mark = NodeRef::new();
        handles.marks.update_value(|marks| {
            marks.insert(number, mark);
        });
        view! {
            column(class = "chat-msg") {
                box(node_ref = mark, style:height = format!("{height}px"))
            }
        }
    };
    view! {
        column(class = "chat-scroll", style:height = "500px", style:width = "340px") {
            ChatList(
                items = handles.lines.into(),
                id = |line: &Line| line.0,
                version = |line: &Line| line.2,
                row = row,
                of = handles.of.into(),
                following = handles.following,
                away = handles.away
            ) {
                box(node_ref = handles.port)
            }
        }
    }
}

struct Window {
    harness: Harness<Box<dyn AppHandler>>,
    handles: Handles,
}

impl Window {
    fn open(scale: f64) -> Self {
        let mut built: Option<Box<dyn AppHandler>> = None;
        app()
            .with_size(1200.0, 900.0)
            .with_stylesheet(crate::css::SHEET)
            .with_renderer(Box::new(|_: &Arc<dyn Surface>, target| {
                Ok(Box::new(Nowhere {
                    target: Some(target),
                    textures: 0,
                }))
            }))
            .into_handler(chat)
            .expect("the window builds")
            .drive(|app| {
                built = Some(app);
                Ok(())
            })
            .expect("the window is handed over");
        let mut harness = Harness::new(built.expect("a window"));
        let size = Size::new(DevicePx(1200.0), DevicePx(900.0));
        harness.deliver_to_first(SurfaceEvent::ScaleFactorChanged {
            scale_factor: scale,
            size,
        });
        harness.settle(64);
        let handles = HANDLES.take().expect("the view was built");
        // What changed scale is laid out again, and not only moved.
        let lines = handles.lines.get_untracked();
        handles.lines.set(Vec::new());
        harness.settle(64);
        handles.lines.set(lines);
        harness.settle(64);
        Self { harness, handles }
    }

    fn tick(&mut self) {
        self.harness.advance(Duration::from_micros(16_667));
        self.harness.pump();
    }

    /// A row comes, and the oldest goes.
    fn arrive(&self) {
        self.handles.lines.update(|lines| {
            let next = lines.last().map_or(0, |last| last.0 + 1);
            lines.push(line(next));
            lines.remove(0);
        });
    }

    fn wheel(&mut self, lines: f32) {
        self.harness.deliver_to_first(SurfaceEvent::Wheel {
            event: WheelEvent {
                id: PointerId::MOUSE,
                kind: PointerKind::Mouse,
                position: Point::new(CssPx(100.0), CssPx(200.0)),
                delta: ScrollDelta::Lines { x: 0.0, y: lines },
                phase: ScrollPhase::Discrete,
            },
            modifiers: Modifiers::NONE,
            timestamp: Timestamp::ORIGIN,
        });
    }

    fn glide(&mut self) {
        for _ in 0..40 {
            self.tick();
        }
    }

    /// Where the middles of these rows are in the window.
    fn tops(&self, rows: Range<u32>) -> Vec<f32> {
        rows.map(|row| {
            let mark = self.handles.marks.with_value(|marks| marks[&row]);
            mark.window_bounds().expect("a row is laid out").origin.y.0
        })
        .collect()
    }

    /// How far the end of the newest row is from where it is at the end.
    fn newest(&self) -> f32 {
        let last = self
            .handles
            .lines
            .with_untracked(|lines| lines[lines.len() - 1].0);
        self.tops(last..last + 1)[0]
    }
}

#[test]
fn a_following_list_never_leaves_the_newest_row() {
    for scale in [1.0, 1.25, 1.5] {
        let mut window = Window::open(scale);
        for step in 0..60 {
            for _ in 0..=(step % 4) {
                window.arrive();
            }
            window.tick();
            assert!(
                window.handles.following.get_untracked(),
                "step {step} at {scale}"
            );
            assert!(!window.handles.away.get_untracked());
            let top = window.newest();
            window.harness.settle(64);
            assert!(
                (top - window.newest()).abs() < 0.5,
                "the first frame of step {step} at {scale} was not at the end"
            );
        }
    }
}

#[test]
fn rows_that_come_and_go_move_nothing_the_reader_sees() {
    for scale in [1.0, 1.1, 1.25, 1.35, 1.5, 1.75, 2.0, 2.25] {
        let mut window = Window::open(scale);
        window.wheel(-10.0);
        window.glide();
        assert!(!window.handles.following.get_untracked());
        assert!(window.handles.away.get_untracked());
        let rows = 150..ROWS;
        let before = window.tops(rows.clone());
        for step in 0..40 {
            window.arrive();
            // One in the middle of what shows is built again as well.
            window.handles.lines.update(|lines| {
                for line in lines.iter_mut().filter(|line| line.0 % 5 == step % 5) {
                    line.2 += 1;
                }
            });
            window.tick();
            assert_eq!(window.tops(rows.clone()), before, "step {step} at {scale}");
        }
    }
}

#[test]
fn the_reader_leaves_and_comes_back() {
    let mut window = Window::open(1.0);
    // Rows that come while the wheel is still turning do not take it back.
    window.wheel(-3.0);
    for _ in 0..10 {
        window.arrive();
        window.tick();
    }
    window.glide();
    assert!(window.handles.away.get_untracked());

    window.handles.following.set(true);
    window.tick();
    window.glide();
    assert!(!window.handles.away.get_untracked());

    window.wheel(-10.0);
    window.glide();
    assert!(window.handles.away.get_untracked());
    window.wheel(30.0);
    window.glide();
    assert!(window.handles.following.get_untracked());

    window.wheel(-10.0);
    window.glide();
    window.handles.of.set(Some(2));
    window.tick();
    assert!(window.handles.following.get_untracked());
}

#[test]
fn a_nudge_is_forgotten_when_the_next_row_comes() {
    let start = Instant::now();
    let later = start + WHEEL;
    let at = |offset| Place {
        offset,
        content: 1000.0,
        port: 400.0,
    };
    let mut follow = Follow::default();
    assert!(follow.moved(true, at(600.0), start));
    assert!(follow.wheel_up(start));
    assert!(!follow.moved(false, at(590.0), start));
    assert!(!follow.arrived(false, start));
    assert!(follow.arrived(false, later));
    // Further away it is no nudge.
    assert!(!follow.moved(false, at(500.0), later));
    assert!(!follow.arrived(false, later));
    // The scrollbar turns no wheel.
    assert!(follow.moved(false, at(600.0), later));
    assert!(!follow.moved(true, at(400.0), later));
}
