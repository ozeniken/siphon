//! How large the text of the window is.
//!
//! The style sheet multiplies every length of text by `--text`, and a box with a
//! fixed height grows by `--text-room` for each line of text in it. Pictures, icons
//! and the space between things keep their size.

use std::time::Duration;

use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::TextSize;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::view::install_stylesheet;
use zgui::vocab::Key;
use zgui::vocab::Modifiers;
use zgui_ui::prelude::*;

/// The height of one line of a control's text at the normal size.
const LINE: f32 = 17.0;

/// What the toast of a new size starts with.
const TOAST: &str = "Text size";

/// How much taller a line of text is than at the normal size. A box never gets
/// smaller than it normally is.
pub(super) fn room(size: TextSize) -> f32 {
    (LINE * (size.factor() - 1.0)).max(0.0).round()
}

/// The window width at which the text needs what `normal` pixels are for at the
/// normal size. About half of a width is text.
pub(super) fn width(normal: f32, size: TextSize) -> f32 {
    normal * f32::midpoint(1.0, size.factor())
}

/// The sheet that gives the window its text size. In a narrow window the buttons in the
/// top bar are only their icons, and in a narrower one the name goes too.
fn sheet(size: TextSize) -> String {
    format!(
        ":root {{ --text: {}; --text-room: {}px; }}
@media (max-width: {}px) {{ .bar-label {{ display: none; }} }}
@media (max-width: {}px) {{ .brand-name {{ display: none; }} .seg-btn {{ padding: 6px 14px; }} }}",
        size.factor(),
        room(size),
        width(1100.0, size),
        width(1000.0, size),
    )
}

/// Keeps the window's text at the size in the settings.
pub(super) fn follow(settings: RwSignal<ClientSettings, LocalStorage>) {
    let effect = RenderEffect::new(move |shown: Option<TextSize>| {
        let size = settings.with(|settings| settings.text_size);
        if shown != Some(size) {
            install_stylesheet("text-size", &sheet(size));
        }
        size
    });
    let _kept = StoredValue::new_local(effect);
}

fn set(settings: RwSignal<ClientSettings, LocalStorage>, size: TextSize) {
    if settings.with_untracked(|settings| settings.text_size) != size {
        crate::settings::update(settings, |settings| settings.text_size = size);
    }
}

/// The size a key asks for when the text has the size `now`, or `None` when the key
/// is for something else.
fn stepped(key: &Key, modifiers: Modifiers, now: TextSize) -> Option<TextSize> {
    if !modifiers.control() || modifiers.alt() || modifiers.meta() {
        return None;
    }
    let Key::Character(key) = key else {
        return None;
    };
    match key.as_str() {
        // Plus is Shift and "=" on many keyboards.
        "+" | "=" => Some(now.larger().unwrap_or(now)),
        "-" | "_" => Some(now.smaller().unwrap_or(now)),
        "0" => Some(TextSize::NORMAL),
        _ => None,
    }
}

/// Ctrl and plus, minus or 0 make the text larger, smaller or normal again, also
/// while something is typed. Tells whether it was one of them.
pub(super) fn key(
    ev: &EventCx<'_, events::KeyDown>,
    settings: RwSignal<ClientSettings, LocalStorage>,
    toasts: Option<&ToastQueue>,
) -> bool {
    let now = settings.with_untracked(|settings| settings.text_size);
    let Some(size) = stepped(&ev.key, ev.modifiers, now) else {
        return false;
    };
    set(settings, size);
    if let Some(toasts) = toasts {
        let toast = Toast::new(format!("{TOAST} {size}")).duration(Duration::from_secs(2));
        // One toast for a key pressed again and again.
        let last = toasts
            .live()
            .into_iter()
            .find(|queued| queued.toast.title().starts_with(TOAST));
        if !last.is_some_and(|last| toasts.replace(last.id, toast.clone())) {
            toasts.push(toast);
        }
    }
    ev.prevent_default();
    true
}

/// The text size in the settings.
pub(super) fn text_size_setting(settings: RwSignal<ClientSettings, LocalStorage>) -> impl IntoView {
    let size = Signal::derive_local(move || settings.with(|settings| settings.text_size));
    let step = move |to: fn(TextSize) -> Option<TextSize>| {
        move |_: &mut EventCx<'_, events::Click>| {
            if let Some(size) = to(size.get_untracked()) {
                set(settings, size);
            }
        }
    };
    view! {
        row(class = "setting-row last") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Text size"}
                text(class = "s-sub") {"Only the text. Also Ctrl and + or −, and Ctrl+0 for the normal size."}
            }
            if move || size.get() != TextSize::NORMAL {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = move |_| set(settings, TextSize::NORMAL)
                ) {"Reset"}
            }
            control(
                class = "btn text-step",
                tabindex = Focus::Sequential,
                class:disabled = move || size.get().smaller().is_none(),
                a11y:label = "Smaller text",
                on:click = step(TextSize::smaller)
            ) {"−"}
            text(class = "text-step__now") {{move || size.get().to_string()}}
            control(
                class = "btn text-step",
                tabindex = Focus::Sequential,
                class:disabled = move || size.get().larger().is_none(),
                a11y:label = "Larger text",
                on:click = step(TextSize::larger)
            ) {"+"}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use zgui_ui_tokens::prelude::*;

    use super::*;
    use crate::app::headless::Screen;

    type Parts = (RwSignal<ClientSettings, LocalStorage>, [NodeRef; 4]);

    thread_local! {
        static PARTS: RefCell<Option<Parts>> = const { RefCell::new(None) };
    }

    /// A window with a name, a button, a control of ZGUI's and a picture.
    fn open() -> (Screen, Parts) {
        let window = app()
            .with_stylesheet(crate::css::SHEET)
            .with_fonts(crate::app::fonts().expect("the shipped fonts load"));
        let screen = Screen::open(window, (800.0, 600.0), || {
            let settings = RwSignal::new_local(ClientSettings::default());
            follow(settings);
            let parts @ [name, button, badge, picture] = std::array::from_fn(|_| NodeRef::new());
            PARTS.set(Some((settings, parts)));
            let css = Theme::dark().with_css(crate::css::THEME_CSS);
            view! {
                ThemeProvider(scheme = ColorScheme::Dark, dark = Signal::stored_local(css)) {
                    column(class = "app") {
                        row(class = "chat-msg-line", node_ref = name) {"Alice"}
                        control(class = "btn", node_ref = button) {"Follow"}
                        row(node_ref = badge) {
                            Badge {"New"}
                        }
                        box(class = "avatar", node_ref = picture) {"A"}
                    }
                }
            }
        });
        (screen, PARTS.take().expect("the window was built"))
    }

    fn heights(parts: &[NodeRef; 4]) -> [f32; 4] {
        parts.map(|node| node.window_bounds().expect("it shows").size.height.0)
    }

    #[test]
    fn a_larger_size_makes_the_text_larger_and_leaves_pictures() {
        let (mut screen, (settings, parts)) = open();
        let before = heights(&parts);
        settings.update(|settings| settings.text_size = TextSize::from(200));
        screen.settle();
        let after = heights(&parts);
        assert!(
            before[0].mul_add(-2.0, after[0]).abs() < 0.5,
            "{before:?} {after:?}"
        );
        assert!(
            (after[1] - before[1] - LINE).abs() < 0.5,
            "{before:?} {after:?}"
        );
        assert!(after[2] > before[2] + 10.0, "{before:?} {after:?}");
        assert!((after[3] - before[3]).abs() < 0.5, "{before:?} {after:?}");
    }

    #[test]
    fn a_smaller_size_leaves_the_buttons_as_tall_as_they_are() {
        let (mut screen, (settings, parts)) = open();
        let before = heights(&parts);
        settings.update(|settings| settings.text_size = TextSize::from(80));
        screen.settle();
        let after = heights(&parts);
        assert!(after[0] < before[0], "{before:?} {after:?}");
        assert!((after[1] - before[1]).abs() < 0.5, "{before:?} {after:?}");
    }

    #[test]
    fn a_shortcut_needs_control_alone() {
        let size =
            |key: &str, modifiers| stepped(&Key::character(key), modifiers, TextSize::NORMAL);
        let control = Modifiers::CONTROL;
        assert_eq!(
            size("+", control | Modifiers::SHIFT),
            TextSize::NORMAL.larger()
        );
        assert_eq!(size("=", control), TextSize::NORMAL.larger());
        assert_eq!(size("-", control), TextSize::NORMAL.smaller());
        assert_eq!(size("0", control), Some(TextSize::NORMAL));
        assert_eq!(size("+", Modifiers::SHIFT), None);
        assert_eq!(size("f", control), None);
        let largest = TextSize::from(200);
        assert_eq!(
            stepped(&Key::character("+"), control, largest),
            Some(largest)
        );
    }
}
