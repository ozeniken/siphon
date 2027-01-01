//! The list in a real window without a screen: the real layout, scrolling and
//! input, and a renderer that draws nothing.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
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
    /// A row that is taller than its line says, and by how much: its pictures
    /// came after it.
    grown: RwSignal<(u32, f32), LocalStorage>,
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
        grown: RwSignal::new_local((0, 0.0)),
    };
    HANDLES.set(Some(handles));
    let row = move |(number, height, _): Line| {
        let mark = NodeRef::new();
        handles.marks.update_value(|marks| {
            marks.insert(number, mark);
        });
        let height = move || {
            let (row, by) = handles.grown.get();
            Some(format!(
                "{}px",
                if row == number { height + by } else { height }
            ))
        };
        view! {
            column(class = "chat-msg") {
                box(node_ref = mark, style:height = height)
            }
        }
    };
    view! {
        column(class = "chat-scroll", node_ref = handles.port, style:height = "500px", style:width = "340px") {
            ChatList(
                items = Memo::new(move |_| handles.lines.get()),
                id = |line: &Line| line.0,
                version = |line: &Line| line.2,
                row = row,
                of = handles.of.into(),
                following = handles.following,
                away = handles.away
            ) {
                box()
            }
        }
    }
}

struct Window {
    harness: Harness<Box<dyn AppHandler>>,
    handles: Handles,
    scale: f32,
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
        Self {
            harness,
            handles,
            scale: scale as f32,
        }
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

    /// The rows that show whole, and where each is.
    fn seen(&self) -> Vec<(u32, f32)> {
        let port = self
            .handles
            .port
            .window_bounds()
            .expect("the list is there");
        let (top, end) = (port.origin.y.0, port.origin.y.0 + port.size.height.0);
        let mut seen: Vec<(u32, f32)> = self.built();
        seen.retain(|row| row.1 >= top && 70.0_f32.mul_add(self.scale, row.1) <= end);
        seen
    }

    /// The rows that are built, and where each is.
    fn built(&self) -> Vec<(u32, f32)> {
        let mut built: Vec<(u32, f32)> = self.handles.marks.with_value(|marks| {
            let place = |mark: &NodeRef| Some(mark.window_bounds()?.origin.y.0);
            let rows = marks.iter();
            rows.filter_map(|(row, mark)| Some((*row, place(mark)?)))
                .collect()
        });
        built.sort_by_key(|row| row.0);
        built
    }

    /// Whether rows cover all of what the list shows.
    fn covered(&self) -> bool {
        let port = self
            .handles
            .port
            .window_bounds()
            .expect("the list is there");
        let (top, end) = (port.origin.y.0, port.origin.y.0 + port.size.height.0);
        let built = self.built();
        let gap = 10.0 * self.scale;
        let last = built[built.len() - 1];
        built[0].1 <= top + gap
            && line(last.0).1.mul_add(self.scale, last.1) >= end - gap
            && built.windows(2).all(|pair| pair[1].0 == pair[0].0 + 1)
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
        let before = window.seen();
        assert!(before.len() > 5, "{before:?}");
        for step in 0..100 {
            window.arrive();
            // One in the middle of what shows is built again as well.
            window.handles.lines.update(|lines| {
                for line in lines.iter_mut().filter(|line| line.0 % 5 == step % 5) {
                    line.2 += 1;
                }
            });
            window.tick();
            assert_eq!(window.seen(), before, "step {step} at {scale}");
        }
    }
}

#[test]
fn only_the_rows_around_what_shows_are_built() {
    let mut window = Window::open(1.0);
    let few = |window: &Window| {
        let built = window.built().len();
        assert!(built < 50, "{built} rows are built");
        assert!(window.covered(), "{:?}", window.built());
    };
    few(&window);
    // Another chat, in place of one that was scrolled back.
    window.wheel(-20.0);
    window.glide();
    few(&window);
    window.handles.of.set(Some(2));
    window
        .handles
        .lines
        .set((1000..1000 + ROWS).map(line).collect());
    window.tick();
    few(&window);
    let top = window.newest();
    window.harness.settle(64);
    assert!(
        (top - window.newest()).abs() < 0.5,
        "not at the end at once"
    );
}

#[test]
fn scrolling_through_rows_never_built_shows_no_gap_and_no_jump() {
    for scale in [1.0, 1.25, 1.5] {
        let mut window = Window::open(scale);
        for lines in [-3.0, 3.0] {
            let mut before = window.seen();
            for step in 0..400 {
                if step % 4 == 0 {
                    window.wheel(lines);
                }
                window.tick();
                assert!(window.covered(), "step {step} at {scale}");
                let now = window.seen();
                for (row, at) in &now {
                    let was = before.iter().find(|before| before.0 == *row);
                    if let Some((_, was)) = was {
                        let by = (at - was) * -lines.signum();
                        assert!(
                            by >= -1.0,
                            "row {row} went back by {by}, step {step} at {scale}"
                        );
                    }
                }
                before = now;
            }
            let first = window.built()[0].0;
            assert_eq!(first == 0, lines < 0.0, "it reached the other end");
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

/// Counts the frames ZGUI painted before their layout had settled.
struct Unsettled(Arc<AtomicU32>);

impl tracing::Subscriber for Unsettled {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "zgui::observe"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn a_row_that_grows_while_following_settles_in_its_frame() {
    let count = Arc::new(AtomicU32::new(0));
    let _guard = tracing::subscriber::set_default(Unsettled(Arc::clone(&count)));
    for scale in [1.0, 1.25] {
        let mut window = Window::open(scale);
        // A test on another thread may have been the first to come to ZGUI's
        // warning, which is then off for this one as well.
        tracing::callsite::rebuild_interest_cache();
        count.store(0, Ordering::Relaxed);
        for back in [1, 3, 10] {
            for by in [20.0, 0.0, 30.0, 8.0, 64.0, 0.0] {
                window.handles.grown.set((ROWS - back, by));
                window.tick();
                let top = window.newest();
                window.harness.settle(8);
                assert!(
                    (top - window.newest()).abs() < 0.5,
                    "row {back} from the end, {by} taller at {scale}: not at the end at once"
                );
            }
        }
        assert_eq!(count.load(Ordering::Relaxed), 0, "at {scale}");
    }
}
