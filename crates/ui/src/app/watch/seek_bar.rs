//! The seek bar on a stream.

use siphon_shared::riffle::SilentPart;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::readout::Playback;
use super::readout::Readout;
use crate::app::ViewState;
use crate::app::engine::seek_target;
use crate::app::tile::PendingSeek;
use crate::format::format_duration_ms;

/// The seek bar of one stream, from the start of its broadcast to the live
/// edge, or of a recording. A drag shows where it would land and seeks once it is let go.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn SeekBar(
    id: u64,
    view: ViewState,
    silent: Signal<Vec<SilentPart>, LocalStorage>,
    playback: Signal<Playback, LocalStorage>,
    readout: Signal<Readout, LocalStorage>,
    paused: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let track = NodeRef::new();
    // Where the pointer is on the bar, as a share of it.
    let pointed = RwSignal::new_local(None::<f64>);
    let dragging = RwSignal::new_local(false);
    let seek_to = view.seek_to;
    let share_at = move |x_css: f32| {
        let area = track.window_bounds()?;
        (area.size.width.0 > 0.0).then(|| {
            let x = x_css.mul_add(track.scale(), -area.origin.x.0);
            f64::from(x / area.size.width.0).clamp(0.0, 1.0)
        })
    };
    let target_ms = move |share: f64, (start_ms, end_ms): (u64, u64)| {
        start_ms + (share * end_ms.saturating_sub(start_ms) as f64) as u64
    };
    let shown = Signal::derive_local(move || {
        pointed.get().filter(|_| dragging.get()).unwrap_or_else(|| {
            // A paused stream falls behind before it no longer reads as live.
            let start_ms = playback.with(|playback| {
                playback
                    .recorded_from_ms
                    .or_else(|| (paused.get() || playback.behind_ms().is_some()).then_some(0))
            });
            start_ms.map_or(1.0, |start_ms| readout.get().fraction(start_ms))
        })
    });
    let bubble = Signal::derive_local(move || {
        let bar_ms @ (start_ms, edge_ms) = playback.with(Playback::bar_ms)?;
        let at_ms = target_ms(pointed.get()?, bar_ms);
        if playback.with(|playback| playback.recorded_from_ms.is_some()) {
            return Some(format_duration_ms(at_ms - start_ms));
        }
        Some(match seek_target(at_ms, Some(edge_ms)) {
            PendingSeek::LiveEdge => "Live".to_owned(),
            PendingSeek::Precise(at_ms) => format!(
                "{} (-{})",
                format_duration_ms(at_ms),
                format_duration_ms(edge_ms - at_ms)
            ),
        })
    });
    let percent = |share: f64| Some(format!("{:.3}%", share * 100.0));
    // Only a VOD has them, and its bar starts with the broadcast.
    let of_bar = move |ms: u64| {
        let (_, end_ms) = playback.with(Playback::bar_ms)?;
        percent(ms as f64 / end_ms.max(1) as f64)
    };
    // They have no place before the length is known.
    let marked = Signal::derive_local(move || {
        let known = playback.with(|playback| playback.bar_ms().is_some());
        if known { silent.get() } else { Vec::new() }
    });

    view! {
        box(
            class = "seek",
            class:dragging = move || dragging.get(),
            a11y:label = "Seek",
            on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                ev.capture_pointer();
                dragging.set(true);
                pointed.set(share_at(ev.position.x.0));
            },
            on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| {
                pointed.set(share_at(ev.position.x.0));
            },
            on:pointer_up = move |ev: &mut EventCx<'_, events::PointerUp>| {
                ev.release_pointer();
                if dragging.try_get_untracked() != Some(true) {
                    return;
                }
                dragging.set(false);
                let bar_ms = playback.with_untracked(Playback::bar_ms);
                if let (Some(share), Some(bar_ms)) = (share_at(ev.position.x.0), bar_ms) {
                    seek_to.run((id, target_ms(share, bar_ms)));
                }
            },
            on:pointer_cancel = move |ev: &mut EventCx<'_, events::PointerCancel>| {
                ev.release_pointer();
                dragging.set(false);
                pointed.set(None);
            },
            on:pointer_leave = move |_| if dragging.try_get_untracked() == Some(false) {
                pointed.set(None);
            }
        ) {
            box(class = "seek__track", node_ref = track) {
                box(class = "seek__played", style:width = move || percent(shown.get())) {}
                for part in move || marked.get(), key = |part: &SilentPart| *part {
                    box(
                        class = "seek__silent",
                        style:left = move || of_bar(part.start_ms),
                        style:width = move || of_bar(part.end_ms - part.start_ms)
                    ) {}
                }
                box(class = "seek__thumb", style:left = move || percent(shown.get())) {}
                if move || bubble.get().is_some() {
                    // Kept off the ends, where the tile would cut it.
                    box(
                        class = "seek__bubble",
                        style:left = move || pointed.get().and_then(|share| percent(share.clamp(0.08, 0.92)))
                    ) {
                        text {{move || bubble.get().unwrap_or_default()}}
                    }
                }
            }
        }
    }
}
