//! The button that follows a channel on Twitch, or unfollows it.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::ViewState;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// One channel's button, made anew for each channel. It is left out while
/// nobody is signed in, and while Twitch has not said whether the account can
/// follow the channel.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn FollowButton(
    id: u64,
    state: UiState,
    view: ViewState,
    name: Signal<String, LocalStorage>,
) -> impl IntoView {
    let auth = state.auth;
    let follows = state.follows;
    let changes = state.follow_changes;
    let toasts = use_toaster();
    let asking = RwSignal::new_local(false);

    let account =
        Signal::derive_local(move || auth.with(|auth| Some(auth.account.as_ref()?.user_id)));
    // Read each time the channel comes up, because it can have changed on
    // Twitch's page, and again for another account or connection.
    let intents = Rc::clone(&view.intents);
    let read = RenderEffect::new(move |before: Option<_>| {
        let account = account.get();
        let known = follows.with(|all| all.contains_key(&id));
        let first = before
            .as_ref()
            .is_none_or(|(last, was_known)| *last != account || (*was_known && !known));
        if account.is_some() && first {
            intents.send(Request::GetFollow { channel: id });
        }
        (account, known)
    });
    let _read = StoredValue::new_local(read);
    // An earlier refusal was shown already.
    state.forget_follow_change(id);
    let refused = RenderEffect::new(move |_: Option<()>| {
        let how = changes.with(|all| all.get(&id).cloned());
        if let (Some(Redemption::Refused(why)), Some(toasts)) = (how, &toasts) {
            toasts.push(Toast::new(why).duration(Duration::from_secs(8)));
        }
    });
    let _refused = StoredValue::new_local(refused);

    let following = Signal::derive_local(move || {
        // Nobody can follow themselves.
        account.get().filter(|own| *own != id)?;
        follows.with(|all| all.get(&id).copied().flatten())
    });
    let on = Signal::derive_local(move || following.get() == Some(true));
    let waiting = Signal::derive_local(move || {
        changes.with(|all| all.get(&id) == Some(&Redemption::Waiting))
    });
    let set = UnsyncCallback::new(move |follow: bool| {
        if !waiting.get_untracked()
            && view.intents.send(Request::SetFollow {
                channel: id,
                follow,
            })
        {
            state.set_follow_change(id, Redemption::Waiting);
        }
    });

    view! {
        if move || following.get().is_some() {
            control(
                class = "btn follow-btn",
                class:btn-dark = move || !on.get(),
                class:disabled = move || waiting.get(),
                tabindex = Focus::Sequential,
                a11y:label = move || if on.get() {
                    format!("Unfollow {} on Twitch", name.get())
                } else {
                    format!("Follow {} on Twitch", name.get())
                },
                on:click = move |_| if on.get_untracked() {
                    asking.set(true);
                } else {
                    set.run(true);
                }
            ) {{move || if on.get() { "Following" } else { "Follow" }}}
        }
        AlertDialog(open = asking) {
            AlertDialogContent {
                AlertDialogHeader {
                    AlertDialogTitle {{move || format!("Unfollow {} on Twitch?", name.get())}}
                    AlertDialogDescription {"If you follow again later, your follow date starts over."}
                }
                AlertDialogFooter {
                    AlertDialogCancel {"Keep following"}
                    AlertDialogAction(
                        variant = ButtonVariant::Destructive,
                        on:click = move |_| set.run(false)
                    ) {"Unfollow"}
                }
            }
        }
    }
}
