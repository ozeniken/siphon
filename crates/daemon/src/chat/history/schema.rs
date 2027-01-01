//! `schema.sql` and `cards.sql` as the query builder knows them. A test compares
//! them.

use diesel::allow_tables_to_appear_in_same_query;
use diesel::joinable;
use diesel::table;

table! {
    picture (id) {
        id -> BigInt,
        hash -> Binary,
        bytes -> Binary,
    }
}

table! {
    image (id) {
        id -> BigInt,
        source -> BigInt,
        key -> Binary,
        picture -> Nullable<BigInt>,
        text -> Nullable<Text>,
    }
}

table! {
    scope (id) {
        id -> BigInt,
        room -> Nullable<BigInt>,
        chatter -> Nullable<BigInt>,
    }
}

table! {
    emote (id) {
        id -> BigInt,
        image -> BigInt,
        code -> Text,
        provider -> BigInt,
        animated -> BigInt,
        zero_width -> BigInt,
        effects -> BigInt,
    }
}

table! {
    scope_emote (scope, emote, since) {
        scope -> BigInt,
        emote -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
    }
}

table! {
    badge (id) {
        id -> BigInt,
        name -> Text,
        version -> Text,
    }
}

table! {
    badge_art (id) {
        id -> BigInt,
        badge -> BigInt,
        image -> BigInt,
        title -> Nullable<Text>,
    }
}

table! {
    scope_badge (scope, art, since) {
        scope -> BigInt,
        art -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
    }
}

table! {
    cheermote (id) {
        id -> BigInt,
        image -> BigInt,
        bits -> BigInt,
        prefix -> Text,
    }
}

table! {
    scope_cheermote (scope, cheermote, since) {
        scope -> BigInt,
        cheermote -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
    }
}

table! {
    look (id) {
        id -> BigInt,
        room -> BigInt,
        chatter -> Nullable<BigInt>,
        color -> Nullable<BigInt>,
        name -> Text,
        login -> Nullable<Text>,
    }
}

table! {
    look_badge (look, position) {
        look -> BigInt,
        position -> BigInt,
        badge -> BigInt,
    }
}

table! {
    paint (id) {
        id -> BigInt,
        image -> Nullable<BigInt>,
        gradient -> Nullable<Text>,
        shadow -> Nullable<Text>,
    }
}

table! {
    paint_badge (id) {
        id -> BigInt,
        image -> Nullable<BigInt>,
        title -> Nullable<Text>,
    }
}

table! {
    cosmetic (chatter, since) {
        chatter -> BigInt,
        since -> BigInt,
        paint -> Nullable<BigInt>,
        badge -> Nullable<BigInt>,
    }
}

table! {
    visit (room, opened) {
        room -> BigInt,
        opened -> BigInt,
        closed -> Nullable<BigInt>,
    }
}

table! {
    room_state (room, since) {
        room -> BigInt,
        since -> BigInt,
        joined -> BigInt,
        slow -> Nullable<BigInt>,
        followers -> Nullable<BigInt>,
        emote_only -> BigInt,
        subs_only -> BigInt,
        unique_only -> BigInt,
        points_icon -> Nullable<BigInt>,
    }
}

table! {
    shared_chat (room, since, position) {
        room -> BigInt,
        since -> BigInt,
        position -> BigInt,
        partner -> BigInt,
        until -> Nullable<BigInt>,
    }
}

table! {
    channel (id, since) {
        id -> BigInt,
        since -> BigInt,
        picture -> Nullable<BigInt>,
        name -> Text,
    }
}

table! {
    message (id) {
        id -> BigInt,
        room -> BigInt,
        uuid -> Binary,
        lag -> BigInt,
        look -> Nullable<BigInt>,
        flags -> BigInt,
        kind -> BigInt,
        detail -> Nullable<BigInt>,
        bits -> Nullable<BigInt>,
        source -> Nullable<BigInt>,
        text -> Text,
    }
}

table! {
    message_emote (message, start) {
        message -> BigInt,
        start -> BigInt,
        length -> BigInt,
        image -> BigInt,
    }
}

table! {
    message_notice (message) {
        message -> BigInt,
        words -> Text,
        recipient -> Nullable<BigInt>,
        name -> Nullable<Text>,
    }
}

table! {
    message_reward (message) {
        message -> BigInt,
        reward -> BigInt,
    }
}

table! {
    message_reply (message) {
        message -> BigInt,
        parent -> Nullable<BigInt>,
        quote -> Nullable<BigInt>,
        thread -> Nullable<Binary>,
    }
}

table! {
    quote (id) {
        id -> BigInt,
        uuid -> Binary,
        chatter -> Nullable<BigInt>,
        name -> Text,
        text -> Text,
    }
}

table! {
    message_deletion (message) {
        message -> BigInt,
        at -> BigInt,
    }
}

table! {
    message_delivery (message, since) {
        message -> BigInt,
        since -> BigInt,
        delivery -> BigInt,
    }
}

table! {
    recall (id) {
        id -> BigInt,
        room -> BigInt,
        message -> BigInt,
    }
}

table! {
    moderation (id) {
        id -> BigInt,
        room -> BigInt,
        lag -> BigInt,
        chatter -> Nullable<BigInt>,
        seconds -> Nullable<BigInt>,
        name -> Nullable<Text>,
    }
}

table! {
    reward (id) {
        id -> BigInt,
        room -> BigInt,
        uuid -> Nullable<Binary>,
        automatic -> Nullable<BigInt>,
    }
}

table! {
    reward_label (reward, since) {
        reward -> BigInt,
        since -> BigInt,
        cost -> Nullable<BigInt>,
        title -> Nullable<Text>,
    }
}

table! {
    redemption (id) {
        id -> BigInt,
        room -> BigInt,
        uuid -> Binary,
        lag -> BigInt,
        look -> BigInt,
        reward -> BigInt,
    }
}

table! {
    pin (id) {
        id -> BigInt,
        room -> BigInt,
        until -> Nullable<BigInt>,
        message -> BigInt,
        uuid -> Binary,
        ends -> Nullable<BigInt>,
        pinner -> Nullable<BigInt>,
        name -> Text,
    }
}

table! {
    ballot (id) {
        id -> BigInt,
        room -> BigInt,
        kind -> BigInt,
        uuid -> Binary,
        several -> BigInt,
        vote_cost -> Nullable<BigInt>,
        title -> Text,
    }
}

table! {
    choice (id) {
        id -> BigInt,
        ballot -> BigInt,
        position -> BigInt,
        uuid -> Binary,
        color -> Nullable<BigInt>,
        title -> Text,
    }
}

table! {
    ballot_state (ballot, since) {
        ballot -> BigInt,
        since -> BigInt,
        status -> BigInt,
        ends -> Nullable<BigInt>,
        total -> BigInt,
        winner -> Nullable<BigInt>,
    }
}

table! {
    choice_count (choice, since) {
        choice -> BigInt,
        since -> BigInt,
        points -> BigInt,
        votes -> BigInt,
    }
}

table! {
    choice_leader (choice, since, position) {
        choice -> BigInt,
        since -> BigInt,
        position -> BigInt,
        points -> BigInt,
        won -> Nullable<BigInt>,
        chatter -> Nullable<BigInt>,
        name -> Text,
    }
}

table! {
    choice_stake (choice, since) {
        choice -> BigInt,
        since -> BigInt,
        amount -> Nullable<BigInt>,
        won -> Nullable<BigInt>,
        result -> Nullable<BigInt>,
    }
}

table! {
    ballot_shown (room, kind, since) {
        room -> BigInt,
        kind -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
        ballot -> BigInt,
    }
}

table! {
    raid (room, since) {
        room -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
        target -> BigInt,
        uuid -> Binary,
        viewers -> BigInt,
        goes -> BigInt,
        gone -> BigInt,
        name -> Text,
    }
}

table! {
    hype_train (room, since) {
        room -> BigInt,
        since -> BigInt,
        until -> Nullable<BigInt>,
        level -> BigInt,
        progress -> BigInt,
        goal -> BigInt,
        expires -> BigInt,
        golden -> BigInt,
    }
}

joinable!(image -> picture (picture));
joinable!(emote -> image (image));
joinable!(scope_emote -> emote (emote));
joinable!(badge_art -> badge (badge));
joinable!(badge_art -> image (image));
joinable!(scope_badge -> badge_art (art));
joinable!(cheermote -> image (image));
joinable!(scope_cheermote -> cheermote (cheermote));
joinable!(look_badge -> badge (badge));
joinable!(message_emote -> image (image));
joinable!(message_reward -> reward (reward));
joinable!(message_reply -> quote (quote));
joinable!(ballot_shown -> ballot (ballot));

allow_tables_to_appear_in_same_query!(
    picture,
    image,
    scope,
    emote,
    scope_emote,
    badge,
    badge_art,
    scope_badge,
    cheermote,
    scope_cheermote,
    look,
    look_badge,
    paint,
    paint_badge,
    cosmetic,
    visit,
    room_state,
    shared_chat,
    channel,
    message,
    message_emote,
    message_notice,
    message_reward,
    message_reply,
    quote,
    message_deletion,
    message_delivery,
    recall,
    moderation,
    reward,
    reward_label,
    redemption,
    pin,
    ballot,
    choice,
    ballot_state,
    choice_count,
    choice_leader,
    choice_stake,
    ballot_shown,
    raid,
    hype_train,
);
