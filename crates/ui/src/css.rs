//! The window styling: the zgui-ui theme tokens and the application sheet.
//!
//! `THEME_CSS` is the token block every zgui-ui control reads; `SHEET` is the
//! hand-written CSS for the classes in `app/`. The palette follows the
//! Twitch desktop surfaces measured live: hinted greys for the neutral ramp,
//! with the app's semantic colors (live red, recording violet, error orange)
//! on top.

use zgui::prelude::*;

/// The token block the zgui-ui controls read. It is laid over the dark preset
/// rather than written as a second style sheet so the provider owns the cascade
/// and every control is themed by one palette.
pub const THEME_CSS: &str = r"
    --zui-color-background: oklch(0.165 0.004 285.9);
    --zui-color-foreground: oklch(0.953 0.003 286.3);
    --zui-color-card: oklch(0.210 0.006 285.9);
    --zui-color-card-foreground: oklch(0.953 0.003 286.3);
    --zui-color-popover: oklch(0.210 0.006 285.9);
    --zui-color-popover-foreground: oklch(0.953 0.003 286.3);
    --zui-color-primary: oklch(0.953 0.003 286.3);
    --zui-color-primary-foreground: oklch(0.165 0.004 285.9);
    --zui-color-secondary: oklch(0.271 0.011 285.6);
    --zui-color-secondary-foreground: oklch(0.953 0.003 286.3);
    --zui-color-muted: oklch(0.241 0.008 285.8);
    --zui-color-muted-foreground: oklch(0.571 0.016 285.9);
    --zui-color-accent: oklch(0.271 0.011 285.6);
    --zui-color-accent-foreground: oklch(0.953 0.003 286.3);
    --zui-color-destructive: oklch(0.576 0.209 29.5);
    --zui-color-border: oklch(0.356 0.015 285.6);
    --zui-color-input: oklch(0.356 0.015 285.6);
    --zui-color-ring: oklch(0.546 0.215 262.9);
    --zui-color-tooltip: oklch(0.210 0.006 285.9);
    --zui-color-tooltip-foreground: oklch(0.953 0.003 286.3);
    --zui-color-tooltip-border: oklch(0.356 0.015 285.6);
    --zui-color-control-switch-off: oklch(0.356 0.015 285.6);
    --zui-color-control-switch-thumb: oklch(0.953 0.003 286.3);
    --zui-color-control-switch-thumb-on: oklch(0.165 0.004 285.9);
    --zui-radius-base: 0px;
    /* Menus and lists open outside `.app` and take their font from here. */
    --zui-type-family-sans: UIFont, Archivo, sans-serif;
    --zui-type-size-xs: calc(12px * var(--text));
    --zui-type-size-sm: calc(14px * var(--text));
    --zui-type-size-md: calc(16px * var(--text));
    --zui-type-size-lg: calc(18px * var(--text));
    --zui-type-leading-xs: calc(16px * var(--text));
    --zui-type-leading-sm: calc(20px * var(--text));
    --zui-type-leading-md: calc(24px * var(--text));
    --zui-type-leading-lg: calc(28px * var(--text));
    --zui-motion-ease-standard: ease;
    /* A slim bar in a permanently reserved right strip: the engine cannot do
       `scrollbar-gutter`, so the views that scroll reserve their own gutter. */
    --zui-scrollbar-width: 8px;
";

pub const SHEET: &str = css!(
    r####"
:root {
    /* The text size of the settings, which `app/text_size.rs` replaces: what
       lengths of text are multiplied by, and what a box of a fixed height adds
       for each line in it. */
    --text: 1;
    --text-room: 0px;
    font-size: calc(16px * var(--text));
    /* The Twitch hinted-grey ramp, in OKLCH. Semantic colors and per-channel
       colors are the only other hues. */
    --ink: oklch(0.953 0.003 286.3);
    --ink-2: oklch(0.869 0.008 286.2);
    --ink-3: oklch(0.751 0.016 286.0);
    --paper: oklch(0.165 0.004 285.9);
    --panel: oklch(0.210 0.006 285.9);
    --raised: oklch(0.271 0.011 285.6);
    --dark-3: oklch(0.241 0.008 285.8);
    --line: oklch(0.356 0.015 285.6);
    --line-2: oklch(0.271 0.011 285.6);
    --red: oklch(0.576 0.209 29.5);
    --amber: oklch(0.626 0.125 70.4);
    --yellow: oklch(0.860 0.175 92.0);
    --blue: oklch(0.546 0.215 262.9);
    --error-fg: oklch(0.838 0.090 29.2);
    --ok-fg: oklch(0.716 0.158 153.0);
    --warn-fg: oklch(0.796 0.134 81.4);
    font-family: UIFont, Archivo, sans-serif;
    font-variation-settings: "wght" 400, "wdth" 92;
    color: var(--ink);
}

.app {
    position: relative;
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    min-height: 0;
    overflow: hidden;
    background-color: var(--paper);
    color: var(--ink);
}

/* ============ Top bar (client-side decorations) ============ */
.topbar {
    flex: none;
    height: calc(44px + var(--text-room));
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 0 0 0 14px;
    background-color: var(--paper);
    border-bottom: 1px solid var(--line);
    color: var(--ink);
    position: relative;
    z-index: 30;
}
.topbar-left {
    flex: 1 1 0;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 12px;
    overflow: hidden;
}
/* Never narrower than what is in it: the tabs move to the left first. */
.topbar-right {
    flex: 1 1 0;
    min-width: max-content;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 12px;
}
.brand {
    display: flex;
    align-items: center;
    gap: 9px;
    flex: none;
    min-width: 0;
}
.logo-img {
    height: 28px;
    width: 28px;
    display: block;
    flex: none;
    object-fit: contain;
}
.brand-name {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    letter-spacing: 0.01em;
    font-size: calc(15px * var(--text));
    color: var(--ink);
}
/* A connection is quick, so it is only told about after a while. */
.topbar-conn {
    flex: none;
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: calc(12.5px * var(--text));
    color: var(--ink-2);
    white-space: nowrap;
    animation: topbarConn 1ms linear 2s both;
}
@keyframes topbarConn {
    from { opacity: 0; }
    to { opacity: 1; }
}
.topbar-rec {
    flex: none;
    height: calc(28px + var(--text-room));
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 0 8px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    font-size: calc(12.5px * var(--text));
    color: var(--ink-2);
    white-space: nowrap;
}
.topbar-rec:hover {
    background-color: var(--raised);
    color: var(--ink);
}
.topbar-rec__dot {
    width: 8px;
    height: 8px;
    margin-right: 2px;
    border-radius: 50%;
    background-color: oklch(0.62 0.19 300);
    flex: none;
}
.status-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background-color: var(--amber);
    flex: none;
    opacity: 0.9;
}
.seg {
    position: relative;
    flex: none;
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 3px;
    background-color: var(--raised);
    border: 1px solid var(--line);
    border-radius: 999px;
}
.seg-btn,
.right-tab-btn {
    border: 0;
    background-color: transparent;
    color: var(--ink-3);
    padding: 6px 22px;
    border-radius: 999px;
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 600;
    font-weight: 600;
    font-size: calc(13.5px * var(--text));
    letter-spacing: 0.01em;
    display: flex;
    align-items: center;
    justify-content: center;
    white-space: nowrap;
}
.seg-btn:hover,
.right-tab-btn:hover {
    color: var(--ink);
}
.seg-btn.on,
.right-tab-btn.on {
    color: var(--paper);
}
/* The one mark of a chosen tab, in every row of tabs (`app/tabs.rs`). A
   transition ends, so the window rests again once the pill has arrived. It
   moves by `left` and `top`: ZGUI can leave a strip of the pill behind when a
   transition moves it by `transform`. */
.tab-pill {
    position: absolute;
    border-radius: 6px;
    background-color: var(--raised);
    pointer-events: none;
}
.tab-pill.slides {
    transition-property: left, top, width, height;
    transition-duration: 180ms;
    transition-timing-function: ease-out;
}
/* Placed from inside the border, but measured from outside it. */
.seg > .tab-pill,
.right-tabs > .tab-pill {
    margin-top: -1px;
    margin-left: -1px;
    border-radius: 999px;
    background-color: var(--ink);
}
.settings-tabs > .tab-pill {
    border-radius: 8px;
}
.seg-btn,
.right-tab-btn,
.settings-nav__item,
.chat-pill {
    flex: none;
    white-space: nowrap;
    position: relative;
    transition-property: color;
    transition-duration: 180ms;
}
.account-group {
    display: flex;
    align-items: center;
    gap: 8px;
    flex: none;
}
.account-note {
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
    white-space: nowrap;
}
.account-avatar,
.account-row__avatar {
    width: 28px;
    height: 28px;
    border-radius: 50%;
    background-color: oklch(0.569 0.180 291.8);
    color: var(--ink);
    flex: none;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 14px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    line-height: 1;
}
.account-row__avatar.signed-out {
    background-color: oklch(0.447 0.019 285.6);
}
.caption-btns {
    display: flex;
    align-items: stretch;
    flex: none;
    height: calc(44px + var(--text-room));
    margin-left: 2px;
}
.caption-btn {
    width: 46px;
    height: calc(44px + var(--text-room));
    border: 0;
    background-color: transparent;
    color: var(--ink);
    border-radius: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 0;
    line-height: 1;
    transition-property: background-color, color;
    transition-duration: 120ms;
}
.caption-btn:hover {
    background-color: oklch(0.953 0.003 286.3 / 0.09);
}
.caption-btn:active {
    background-color: oklch(0.953 0.003 286.3 / 0.17);
}
.caption-close:hover {
    background-color: oklch(0.536 0.191 30.1);
}
.caption-glyph {
    display: block;
    flex: none;
    width: 10px;
    height: 10px;
}
.caption-btn .glyph-restore {
    display: none;
}
.caption-btn.is-maximized .glyph-restore {
    display: block;
}
.caption-btn.is-maximized .glyph-max {
    display: none;
}
/* ============ Error strip and update banner ============ */
.error {
    flex: none;
    align-items: center;
    gap: 8px;
    padding: 6px 12px;
    border-radius: 0;
    background-color: oklch(0.27 0.045 25);
    color: oklch(0.86 0.08 25);
    font-size: calc(12px * var(--text));
}
.error__text {
    flex-grow: 1;
    font-size: calc(12px * var(--text));
}
.banner {
    flex: none;
    align-items: center;
    gap: 8px;
    padding: 4px 12px;
    border-radius: 0;
    background-color: oklch(0.25 0.035 155);
    color: oklch(0.84 0.09 155);
    font-size: calc(12px * var(--text));
}
.banner__text {
    flex-grow: 1;
    font-size: calc(12px * var(--text));
}

/* ============ Shared controls ============ */
.app .zui-input {
    height: calc(32px + var(--text-room));
    padding: 4px 9px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--dark-3);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(13px * var(--text));
    line-height: 1.3;
}
.app .zui-native-select {
    height: calc(30px + var(--text-room));
    padding: 4px 30px 4px 8px;
    border: 1px solid var(--line);
    border-radius: 7px;
    background-color: var(--dark-3);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(12.5px * var(--text));
    line-height: 1.3;
}
.zui-native-select__list .zui-native-select__option {
    font-size: calc(13px * var(--text));
}
.app .zui-input:focus-visible,
.app .zui-native-select:focus-visible {
    border-color: var(--blue);
    box-shadow: 0 0 0 2px oklch(0.546 0.215 262.9 / 0.35);
}
.btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
    height: calc(32px + var(--text-room));
    padding: 7px 13px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--raised);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    line-height: 1;
    white-space: nowrap;
}
.btn:hover {
    background-color: oklch(0.30 0.013 285.6);
}
.btn-dark {
    background-color: var(--ink);
    color: var(--paper);
    border-color: var(--ink);
}
.btn-dark:hover {
    background-color: var(--ink-2);
}
/* The code to approve on Twitch. Its mark turns into a check once the code is
   copied, in the same place, so the button keeps its width. */
.login-code {
    gap: 8px;
    flex: none;
    white-space: nowrap;
    transition-property: border-color;
    transition-duration: 150ms;
}
.login-code.copied {
    border-color: var(--ok-fg);
}
.login-code__text {
    letter-spacing: 0.08em;
}
.login-code__mark {
    position: relative;
    flex: none;
    width: 14px;
    height: 14px;
}
.login-code__mark .icon {
    position: absolute;
    left: 0;
    top: 0;
    transition-property: opacity, transform;
    transition-duration: 220ms;
    transition-timing-function: cubic-bezier(0.34, 1.56, 0.64, 1);
}
.login-code__copy {
    color: var(--ink-3);
}
.login-code:hover .login-code__copy {
    color: var(--ink);
}
.login-code__check {
    color: var(--ok-fg);
    opacity: 0;
    transform: scale(0.4);
}
.login-code.copied .login-code__copy {
    opacity: 0;
    transform: scale(0.4);
}
.login-code.copied .login-code__check {
    opacity: 1;
    transform: scale(1);
}
.btn.disabled {
    opacity: 0.5;
}
.btn.on {
    background-color: var(--blue);
    border-color: var(--blue);
    color: var(--paper);
}
.icon {
    display: block;
    flex: none;
    width: 14px;
    height: 14px;
}
.pin-btn .icon {
    width: 13px;
    height: 13px;
}
.tag-pin .icon {
    width: 10px;
    height: 10px;
}
.watch-row-btn .icon {
    width: 10px;
    height: 10px;
}

/* A rounded pill switch, matching the prototype's row and settings toggles. */
.app .zui-switch,
.app .zui-switch.zui-switch--sm {
    width: 37px;
    height: 21px;
    border: 0;
    border-radius: 999px;
    background-color: var(--line);
    box-shadow: none;
    padding: 0;
    align-items: center;
    flex: none;
}
.app .zui-switch:focus-visible,
.app .zui-switch.zui-switch--sm:focus-visible {
    box-shadow: 0 0 0 2px oklch(0.546 0.215 262.9 / 0.6);
}
.app .zui-switch:checked,
.app .zui-switch.zui-switch--sm:checked {
    background-color: var(--ink);
}
.app .zui-switch > .zui-switch__thumb,
.app .zui-switch.zui-switch--sm > .zui-switch__thumb {
    width: 16px;
    height: 16px;
    border-radius: 50%;
    margin-left: 3px;
    margin-right: 0;
    background-color: var(--ink);
    box-shadow: 0 1px 2px oklch(0 0 0 / 0.25);
    transform: translateX(0);
    transition-property: transform;
    transition-duration: var(--zui-motion-duration-normal);
    transition-timing-function: ease;
}
.app .zui-switch:checked > .zui-switch__thumb,
.app .zui-switch.zui-switch--sm:checked > .zui-switch__thumb {
    background-color: var(--paper);
    transform: translateX(15px);
}

/* Custom scroll hosts: engine thumb transparent, ListThumb draws the visible one. */
.scrollable {
    flex-grow: 1;
    min-height: 0;
    background-color: transparent;
}
.scrollable .zui-scroll-area__viewport {
    overflow-y: scroll;
    overflow-x: hidden;
    --zgui-scrollbar-thumb: transparent;
}
.channels {
    background-color: var(--panel);
}
.list-thumb {
    position: absolute;
    top: 0;
    right: 5px;
    width: 6px;
    border-radius: 3px;
    background-color: var(--line);
    pointer-events: none;
}

/* ============ Home: two independent scrolling columns ============ */
.home-view {
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    background-color: var(--paper);
}
.home-wrap {
    max-width: 1440px;
    width: 100%;
    margin: 0 auto;
    padding: 10px 14px 14px;
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    flex-direction: column;
}
.home-grid {
    display: flex;
    gap: 10px;
    align-items: stretch;
    flex: 1 1 auto;
    min-height: 0;
}
.panel {
    background-color: var(--panel);
    border: 1px solid var(--line);
    border-radius: 0;
}
.channels-panel {
    flex: 1 1 auto;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.desk-right {
    flex: 0 0 calc(352px + 11 * var(--text-room));
    width: calc(352px + 11 * var(--text-room));
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
    overflow: hidden;
}
.right-tabs {
    position: relative;
    flex: none;
    display: flex;
    gap: 2px;
    padding: 3px;
    background-color: var(--raised);
    border: 1px solid var(--line);
    border-radius: 999px;
}
.right-tab-btn {
    flex: 1 1 0;
    min-width: 0;
    padding: 6px 4px;
    font-size: calc(13px * var(--text));
}
.right-tab-panel {
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    background-color: var(--panel);
    border: 1px solid var(--line);
}
.panel-head {
    flex: none;
    display: flex;
    align-items: baseline;
    gap: 10px;
    padding: 8px 12px 7px;
    border-bottom: 1px solid var(--line-2);
}
.panel-title {
    font-size: calc(14.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.head-note {
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
    font-weight: 400;
}
.toolbar {
    flex: none;
    display: flex;
    gap: 8px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--line-2);
    flex-wrap: wrap;
    align-items: center;
}
.app .filter-input {
    flex: 1 1 140px;
    min-width: 0;
    width: auto;
}
.add-form {
    display: flex;
    gap: 8px;
    flex: 1 1 220px;
    min-width: 0;
    align-items: center;
}
.app .add-input {
    flex: 1;
    min-width: 90px;
    width: auto;
}

/* Channel rows */
.channel {
    display: flex;
    flex-direction: column;
}
.channel-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 12px;
    border-bottom: 1px solid var(--line-2);
    border-left: 3px solid var(--channel-color, transparent);
    border-radius: 0;
    min-height: 48px;
    background-color: transparent;
    transition-property: background-color;
    transition-duration: 150ms;
}
.channel-row:hover {
    background-color: var(--raised);
}
.channel-row.is-error {
    background-color: oklch(0.238 0.027 76.1);
}
.channel-row.pending {
    opacity: 0.65;
    min-height: 34px;
}
.channel-row.narrow {
    flex-wrap: wrap;
    padding-top: 8px;
    padding-bottom: 8px;
}
.channel-row.narrow .ch-main {
    flex: 1 0 calc(100% - 84px);
}
.channel-row.narrow .ch-name {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
}
.channel-row.narrow .ch-record {
    margin-left: auto;
}
.ch-missing {
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 12px 8px 56px;
    border-bottom: 1px solid var(--line-2);
}
.ch-missing__text {
    flex: 1 1 200px;
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
}
.avatar {
    width: 32px;
    height: 32px;
    border-radius: 50%;
    flex: none;
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--ink);
    font-size: 12px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    letter-spacing: 0.02em;
    overflow: hidden;
}
.avatar-img {
    width: 100%;
    height: 100%;
    border-radius: 50%;
    object-fit: cover;
}
.ch-main {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
}
.ch-name-line {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
}
.status-ball {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    flex: none;
    background-color: oklch(0.447 0.019 285.6);
}
.status-ball.is-live {
    background-color: var(--red);
    animation: livePulse 1.8s steps(4, end) infinite;
}
.status-ball.is-recording {
    /* The streamer's chat color, as set on the row; purple is only the
       fallback for a row that never got one. */
    background-color: var(--channel-color, oklch(0.62 0.19 300));
    animation: livePulse 1.8s steps(4, end) infinite;
}
.status-ball.is-error {
    background-color: var(--amber);
}
/* In steps, and of opacity alone: anything smoother makes ZGUI redraw the whole
   window at every refresh of the display, for as long as a dot is on screen. */
@keyframes livePulse {
    0%, 100% {
        opacity: 1;
    }
    50% {
        opacity: 0.55;
    }
}
.ch-name {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    font-size: calc(14px * var(--text));
    color: var(--ink);
    white-space: nowrap;
}
.ch-login {
    color: var(--ink-3);
    font-size: calc(12px * var(--text));
    font-weight: 400;
    white-space: nowrap;
}
.pin-btn {
    border: 0;
    background-color: transparent;
    color: var(--ink-3);
    padding: 2px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 18px;
    height: 18px;
    flex: none;
    border-radius: 4px;
    opacity: 0;
    transition-property: opacity, color;
    transition-duration: 120ms;
}
.pin-btn:hover {
    color: oklch(0.85 0.12 75);
}
.pin-btn.is-pinned {
    color: oklch(0.75 0.14 75);
    opacity: 0.9;
}
.tag {
    font-size: calc(10.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    letter-spacing: 0.05em;
    padding: 2px 7px;
    border-radius: 999px;
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 4px;
}
.tag-pin {
    background-color: var(--raised);
    color: var(--ink-2);
    border: 1px solid var(--line);
}
.ch-title {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    color: var(--ink-2);
    font-size: calc(13px * var(--text));
    margin-top: 1px;
}
.ch-title.err-title {
    color: var(--warn-fg);
}
.ch-meta.err-meta {
    color: var(--warn-fg);
}
.ch-meta {
    color: var(--ink-3);
    font-size: calc(12px * var(--text));
    margin-top: 1px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    font-variation-settings: "wght" 400, "wdth" 85;
}
.ch-record {
    flex: none;
}
.record-row-btn {
    min-width: 86px;
}
.record-mark {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background-color: var(--red);
}
.record-mark.stop {
    border-radius: 1px;
    background-color: var(--ink);
}
.watch-row-btn {
    flex: none;
    border: 1px solid var(--ink);
    background-color: var(--ink);
    color: var(--paper);
    border-radius: 8px;
    padding: 7px 12px;
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    min-width: 86px;
    height: calc(32px + var(--text-room));
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
}
.watch-row-btn:hover {
    background-color: var(--ink-2);
    border-color: var(--ink-2);
}
.row-chat-btn {
    flex: none;
    min-width: 86px;
}
.row-status-word {
    flex: none;
    min-width: 86px;
    text-align: center;
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
}
.row-remove-btn {
    flex: none;
    width: 26px;
    height: 26px;
    border: 1px solid var(--line);
    background-color: transparent;
    color: var(--ink-3);
    border-radius: 4px;
    font-size: 14px;
    line-height: 1;
    padding: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    opacity: 0;
    transition-property: opacity, background-color, color;
    transition-duration: 120ms;
}
.channel-row:hover .pin-btn,
.channel-row:hover .row-remove-btn {
    opacity: 1;
}
.row-remove-btn:hover {
    background-color: oklch(0.285 0.035 19.5);
    color: var(--ink);
}
.empty-row {
    padding: 22px 16px;
    text-align: center;
    color: var(--ink-3);
    font-size: calc(13px * var(--text));
}

/* ============ Right rail contents ============ */
.merged-subhead {
    display: flex;
    align-items: baseline;
    gap: 10px;
    padding: 9px 12px 7px;
    border-bottom: 1px solid var(--line-2);
    font-size: calc(11px * var(--text));
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    color: var(--ink-2);
    text-transform: uppercase;
}
.merged-subhead .head-note {
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 400, "wdth" 92;
    font-weight: 400;
    letter-spacing: 0;
    text-transform: none;
}
.recording {
    gap: 9px;
    padding: 10px 14px 11px 11px;
    border-bottom: 1px solid var(--line-2);
    border-left: 3px solid var(--channel-color, transparent);
}
.rec-row {
    display: flex;
    gap: 9px;
    align-items: center;
}
.rec-body {
    gap: 3px;
}
/* The whole broadcast, with what is saved filled in. */
.rec-line {
    position: relative;
    height: 12px;
    margin-bottom: 4px;
    background-color: var(--line);
    overflow: hidden;
}
.rec-piece {
    position: absolute;
    top: 0;
    bottom: 0;
    min-width: 1px;
    background-color: var(--ok-fg);
}
.rec-facts {
    display: flex;
    flex-wrap: wrap;
    gap: 0 8px;
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
    white-space: nowrap;
}
.rec-facts.now {
    color: var(--ink);
}
.rec-facts.missing {
    color: var(--warn-fg);
}
.rec-avatar {
    width: 32px;
    height: 32px;
    font-size: 11px;
}
.rec-main {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
}
.rec-title {
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    font-size: calc(13px * var(--text));
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    color: var(--ink);
}
.rec-meta {
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
    margin-top: 1px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.rec-status {
    font-size: calc(11px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    flex: none;
    display: inline-flex;
    align-items: center;
}
.rec-status.done {
    color: var(--ok-fg);
}
.rec-status.writing {
    color: var(--ink-2);
}
.rec-status.failed {
    color: var(--amber);
}
.rec-status.idle {
    color: var(--ink-3);
}
.rec-error {
    font-size: calc(11px * var(--text));
    color: var(--error-fg);
    margin-top: 2px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.rec-stop-btn {
    flex: none;
    border: 1px solid var(--line);
    background-color: var(--raised);
    color: var(--ink);
    border-radius: 4px;
    padding: 3px 9px;
    font-size: calc(11.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    height: calc(24px + var(--text-room));
    display: inline-flex;
    align-items: center;
}
.rec-stop-btn:hover {
    background-color: var(--line);
}
.past-channels {
    display: flex;
    flex-wrap: wrap;
    gap: 7px;
}
.past-channel {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 11px;
    border: 1px solid var(--line);
    border-radius: 999px;
    background-color: var(--raised);
    color: var(--ink);
    font-size: calc(12.5px * var(--text));
}
.past-channel:hover,
.past-channel.on {
    border-color: var(--ink);
}
.past-title {
    margin-top: 14px;
}
.past-list {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 14px;
}
.past {
    flex: none;
    display: flex;
    align-items: center;
    width: 400px;
    padding-right: 6px;
    border-radius: 8px;
}
.past-open {
    flex: 1 1 0;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 8px 10px;
    border: 0;
    background-color: transparent;
    text-align: left;
}
.past .past-delete {
    color: var(--ink-3);
}
.past .past-delete:hover {
    color: var(--ink);
}
.past .past-delete .icon {
    width: 16px;
    height: 16px;
}
.add-list .past {
    width: 100%;
}
.add-list .past-channels {
    padding: 6px 8px 8px;
}
.past:hover,
.past.playing {
    background-color: var(--raised);
}
.past-play {
    flex: none;
    width: 12px;
    height: 12px;
    color: var(--ink-3);
}
.past:hover .past-play,
.past.playing .past-play {
    color: var(--ink);
}
.past-more {
    flex: none;
    width: 100%;
    padding: 10px;
    border: 0;
    background-color: transparent;
    color: var(--ink-2);
    font-size: calc(12.5px * var(--text));
}
.past-more:hover {
    color: var(--ink);
}
.drop .rec-piece {
    left: 0;
}
.drop.locked {
    opacity: 0.55;
}
.drop-picture {
    width: 40px;
    height: 40px;
    flex: none;
    border-radius: 6px;
    overflow: hidden;
    background-color: var(--raised);
}
.drop-img {
    width: 100%;
    height: 100%;
    object-fit: contain;
}
.drop-claim {
    background-color: var(--ink);
    border-color: var(--ink);
    color: var(--paper);
}
.drop-claim:hover {
    background-color: var(--ink-2);
}
.adhoc-record-form {
    flex: none;
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 12px;
    border-top: 1px solid var(--line-2);
    align-items: center;
    background-color: var(--panel);
}
.app .adhoc-input {
    flex: 1 1 150px;
    min-width: 0;
    width: auto;
}
.app .adhoc-quality-input {
    flex: 0 1 92px;
    min-width: 60px;
    width: calc(92px * var(--text));
}
.adhoc-portrait {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
    flex: none;
}

.notif-row {
    display: flex;
    gap: 9px;
    padding: 7px 12px;
    border-bottom: 1px solid var(--line-2);
    border-radius: 0;
    align-items: flex-start;
    transition-property: background-color;
    transition-duration: 150ms;
}
.notif-row:hover {
    background-color: var(--raised);
}
.notif-icon {
    width: 28px;
    height: 28px;
    border-radius: 50%;
    flex: none;
    display: flex;
    align-items: center;
    justify-content: center;
    background-color: var(--raised);
    color: var(--ink-2);
    font-size: 13px;
}
.notif-icon.live {
    color: oklch(0.72 0.18 29.5);
}
.notif-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
}
.notif-summary {
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.notif-body {
    font-size: calc(12.5px * var(--text));
    color: var(--ink-2);
    line-height: 1.35;
}
.notif-time {
    font-size: calc(11.5px * var(--text));
    color: var(--ink-3);
    flex: none;
    padding-top: 2px;
}
.notif-empty {
    padding: 9px 12px;
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
    text-align: center;
}
.utility-body {
    padding: 9px 12px 11px;
    display: flex;
    flex-direction: column;
}
.filter-sub-inline {
    padding-bottom: 10px;
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
}
.chips {
    display: flex;
    flex-wrap: wrap;
    gap: 7px;
    margin-bottom: 11px;
}
.chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    background-color: var(--raised);
    border: 1px solid var(--line);
    border-radius: 999px;
    padding: 4px 6px 4px 11px;
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
}
.chip__text {
    font-size: calc(12.5px * var(--text));
    color: var(--ink);
}
.chip__x {
    border: 0;
    background-color: var(--line);
    width: 18px;
    height: 18px;
    border-radius: 50%;
    line-height: 1;
    color: var(--ink);
    font-size: 12px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 0;
    flex: none;
}
.chip__x:hover {
    background-color: var(--ink);
    color: var(--paper);
}
.inline-add {
    display: flex;
    gap: 8px;
    align-items: center;
}
.app .inline-add__input {
    flex: 1;
    min-width: 0;
    width: auto;
}
.log-line {
    font-family: monospace;
    font-size: calc(11.5px * var(--text));
    line-height: 1.75;
    color: var(--ink-2);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.log-line.warn {
    color: var(--warn-fg);
}
.setting-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 5px 0;
    border-bottom: 1px solid var(--line-2);
    font-size: calc(13px * var(--text));
}
.setting-row.last {
    border-bottom: 0;
}
.setting-slider.setting-slider {
    width: 180px;
    flex: none;
}
.setting-amount {
    width: calc(40px * var(--text));
    flex: none;
    text-align: right;
    color: var(--ink-2);
}
.btn.text-step {
    width: calc(32px + var(--text-room));
    flex: none;
    padding: 0;
    font-size: calc(16px * var(--text));
}
.text-step__now {
    width: calc(40px * var(--text));
    flex: none;
    text-align: center;
    font-variant-numeric: tabular-nums;
    font-size: calc(13px * var(--text));
}
.s-label {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    font-size: calc(13px * var(--text));
    color: var(--ink);
}
.s-label__name {
    font-size: calc(13px * var(--text));
    color: var(--ink);
}
.s-sub {
    font-size: calc(11.5px * var(--text));
    color: var(--ink-3);
    font-weight: 400;
}
.s-problem {
    font-size: calc(11.5px * var(--text));
    color: var(--warn-fg);
    font-weight: 400;
}
.setting-edit {
    display: flex;
    gap: 6px;
    align-items: center;
    padding: 0 0 8px;
    border-bottom: 1px solid var(--line-2);
}
.app .setting-edit__input {
    flex: 1;
    min-width: 0;
    width: auto;
    height: calc(30px + var(--text-room));
}
.setting-edit.last {
    border-bottom: 0;
}
.settings-subhead {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 0 2px;
    font-size: calc(11px * var(--text));
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    text-transform: uppercase;
    color: var(--ink-2);
}
.remote-daemon {
    display: flex;
    flex-direction: column;
    gap: 7px;
}
.remote-fields {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
    align-items: center;
}
.app .remote-field {
    flex: 1 1 130px;
    min-width: 0;
    width: auto;
    font-size: calc(12.5px * var(--text));
}
.app .remote-field--code {
    flex: 0 1 112px;
}
.remote-status {
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
}
.remote-status.bad {
    color: var(--error-fg);
}
.remote-status.good {
    color: var(--ok-fg);
}
.account-row {
    display: flex;
    align-items: center;
    gap: 10px;
}
.account-row__avatar {
    width: 32px;
    height: 32px;
}
.account-row__main {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
}
.account-row__name {
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.account-row__sub {
    font-size: calc(11.5px * var(--text));
    color: var(--ink-3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}

/* ============ Settings: sections on the left, one section on the right ============ */
.settings-view {
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    align-items: stretch;
    max-width: 1440px;
    width: 100%;
    margin: 0 auto;
    padding: 10px 14px 14px;
    gap: 14px;
}
.settings-nav {
    flex: 0 0 calc(150px * var(--text));
    width: calc(150px * var(--text));
    display: flex;
    flex-direction: column;
    min-height: 0;
    overflow-y: auto;
    gap: 2px;
}
.settings-tabs {
    position: relative;
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 2px;
}
.settings-nav__item {
    border: 0;
    background-color: transparent;
    color: var(--ink-2);
    border-radius: 8px;
    height: calc(32px + var(--text-room));
    padding: 0 10px;
    display: flex;
    align-items: center;
    font-size: calc(13px * var(--text));
}
.settings-nav__item.starts-group {
    margin-top: 14px;
}
.settings-nav__item:hover {
    color: var(--ink);
    background-color: var(--panel);
}
.settings-nav__item.on {
    background-color: transparent;
    color: var(--ink);
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
}
.settings-page {
    flex: 1 1 0;
    min-width: 0;
    min-height: 0;
}
.settings-body {
    max-width: calc(680px + 10 * var(--text-room));
    padding: 4px 18px 18px 4px;
    display: flex;
    flex-direction: column;
}
.settings-title {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    font-size: calc(16px * var(--text));
    color: var(--ink);
}
.settings-title-line {
    display: flex;
    align-items: center;
    gap: 8px;
    padding-bottom: 6px;
}
.tag-place {
    background-color: transparent;
    color: var(--ink-3);
    border: 1px solid var(--line);
    font-size: calc(10px * var(--text));
    letter-spacing: 0.02em;
    padding: 1px 6px;
    text-transform: none;
}
.settings-quit {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 8px 10px 0;
    border-top: 1px solid var(--line);
}
.place-key {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
    padding: 0 10px 6px;
}
.earning__title-line {
    display: flex;
    align-items: center;
    gap: 8px;
}
.settings-body .setting-row,
.chan-body .setting-row {
    min-height: 42px;
}
.settings-body .settings-subhead {
    padding-top: 18px;
}
.word-filter {
    padding-top: 6px;
    display: flex;
    flex-direction: column;
}

/* Settings: priorities */
.prio-page {
    display: flex;
    flex-direction: column;
    gap: 10px;
}
.earning {
    flex: none;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 0 18px;
    min-height: 50px;
    padding: 0 14px 0 12px;
}
.earning__label {
    display: flex;
    flex-direction: column;
    flex: none;
}
.earning__switches {
    display: flex;
    flex-direction: column;
    flex: none;
    gap: 8px;
    padding: 10px 0;
}
.earning__switch {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    font-size: calc(13px * var(--text));
}
.earning__title {
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.earning__slot {
    display: flex;
    align-items: center;
    gap: 8px;
}
.prio-lists {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    align-items: stretch;
    gap: 10px;
}
.prio-list {
    flex: 1 1 0;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.prio-head {
    flex: none;
    display: flex;
    flex-direction: column;
    padding: 8px 12px 7px;
    border-bottom: 1px solid var(--line-2);
}
/* `ROW_HEIGHT` in `priorities.rs` is this height. */
.prio-row {
    position: relative;
    box-sizing: border-box;
    width: 100%;
    height: calc(44px + 2 * var(--text-room));
    border: 0;
    border-radius: 0;
    color: var(--ink);
    text-align: left;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 0 14px 0 10px;
    background-color: var(--panel);
    border-bottom: 1px solid var(--line-2);
    cursor: grab;
}
.prio-row .ch-main {
    padding-left: 2px;
}
.prio-row:hover {
    background-color: var(--raised);
}
/* Only while dragging: on release the rows are already where they belong. */
.prio-rows.dragging .prio-row {
    transition-property: transform;
    transition-duration: 120ms;
    cursor: grabbing;
}
.prio-rows.dragging .prio-row.held {
    transition-duration: 0ms;
    z-index: 2;
    background-color: var(--raised);
    box-shadow: 0 4px 14px oklch(0 0 0 / 0.45);
}
.prio-grip {
    color: var(--ink-3);
}
.prio-rank {
    flex: none;
    width: 18px;
    text-align: right;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.avatar-small {
    width: 28px;
    height: 28px;
    font-size: 11px;
}
/* Settings: one channel */
.chan-page {
    display: flex;
    align-items: stretch;
    gap: 10px;
}
.chan-list {
    flex: 0 0 calc(230px + 6 * var(--text-room));
    width: calc(230px + 6 * var(--text-room));
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.chan-pick {
    border: 0;
    border-radius: 0;
    background-color: transparent;
    color: var(--ink);
    display: flex;
    align-items: center;
    gap: 9px;
    min-height: 44px;
    padding: 0 12px;
    border-bottom: 1px solid var(--line-2);
    text-align: left;
}
.chan-pick:hover,
.chan-pick.on {
    background-color: var(--raised);
}
.chan-detail {
    flex: 1 1 0;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.chan-head {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 14px;
    border-bottom: 1px solid var(--line-2);
}
.chan-body {
    max-width: calc(680px + 10 * var(--text-room));
    padding: 2px 18px 14px 14px;
    display: flex;
    flex-direction: column;
}

/* ============ Watch ============ */
/* The video is drawn under the interface, so whatever is over it paints
   nothing while a stream plays. The window is black behind both. */
.app.over-video {
    background-color: transparent;
}
.watch-wrap {
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    overflow: hidden;
}
.video-col {
    position: relative;
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.wall-wrap {
    position: relative;
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    justify-content: center;
    align-items: center;
    overflow: hidden;
}
/* The tiles are placed by `app/layout.rs`. */
.wall-grid {
    position: absolute;
    left: 0;
    top: 0;
    width: 100%;
    height: 100%;
}
.wall-grid.dragging,
.wall-grid.dragging .wall-body {
    cursor: grabbing;
}
.wall-tile {
    position: absolute;
    display: flex;
    flex-direction: column;
    overflow: hidden;
}
.wall-body {
    flex: 1;
    min-height: 0;
    display: flex;
    width: 100%;
    padding: 0;
    border: 0;
    background-color: transparent;
    align-items: stretch;
}
/* The tile's body holds the pointer from the press on. ZGUI makes a click of
   that only if the body itself was pressed, not something in it. */
.wall-video {
    pointer-events: none;
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 100%;
    flex: 1;
    overflow: hidden;
    background-color: oklch(0 0 0);
}
.wall-video.playing {
    background-color: transparent;
}
/* Twitch's preview, until the stream has a picture of its own. It reaches past
   the tile, to keep most of the blur's soft edge outside. */
.wall-preview {
    position: absolute;
    left: -48px;
    top: -48px;
    width: calc(100% + 96px);
    height: calc(100% + 96px);
    object-fit: cover;
    filter: blur(32px);
}
/* While a tile is dragged over another, only those two stay bright, and the ones
   in sync with them if that is what the drag does. */
.tile-drop {
    position: absolute;
    left: 0;
    top: 0;
    width: 100%;
    height: 100%;
    align-items: center;
    justify-content: center;
    pointer-events: none;
    background-color: oklch(0 0 0 / 0.6);
}
/* The name of the dragged stream, beside the pointer. */
.drag-ghost {
    position: absolute;
    pointer-events: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 12px 6px 6px;
    border: 1px solid var(--line);
    border-radius: 99px;
    background-color: var(--raised);
    color: var(--ink);
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    white-space: nowrap;
}
.drag-ghost .menu-dot {
    margin-left: 2px;
}
.drag-ghost .avatar {
    width: 28px;
    height: 28px;
}
/* The buttons for the whole wall while full screen hides the bars. */
.wall-strip {
    position: absolute;
    right: 0;
    top: 45%;
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 4px;
    border-radius: 10px 0 0 10px;
    background-color: oklch(0.21 0.006 285.9 / 0.94);
    transition-property: opacity;
    transition-duration: 150ms;
}
.controls-idle .wall-strip {
    opacity: 0;
    pointer-events: none;
}
.controls-idle .wall-strip.open {
    opacity: 1;
    pointer-events: auto;
}
.strip-add.strip-add {
    width: 32px;
    height: 32px;
    flex: none;
    padding: 0;
    border-radius: 6px;
    color: var(--ink);
}
.strip-add.strip-add:hover {
    background-color: oklch(1 0 0 / 0.18);
}
.strip-add .icon {
    width: 18px;
    height: 18px;
}
.tile-note {
    position: relative;
    font-size: calc(14px * var(--text));
    color: var(--ink);
    padding: 6px 12px;
    border-radius: 6px;
    background-color: oklch(0 0 0 / 0.6);
}
/* What a stream shows that plays without its picture. */
.tile-sound {
    align-items: center;
    gap: 10px;
}
.tile-sound .avatar {
    width: 72px;
    height: 72px;
    font-size: 26px;
}
.wall-tile.tiny .tile-sound .avatar {
    width: 40px;
    height: 40px;
    font-size: 15px;
}

/* The controls on a stream's picture. Only the controls themselves take the
   pointer: anywhere else a click, a drag or a double click is the picture's. */
.tile-top,
.tile-bottom {
    position: absolute;
    left: 0;
    right: 0;
    opacity: 0;
    pointer-events: none;
    transition-property: opacity;
    transition-duration: 150ms;
}
.wall-tile.shown .tile-top,
.wall-tile.shown .tile-bottom {
    opacity: 1;
}
.wall-tile.shown .tile-top .btn,
.wall-tile.shown .tile-top .text-btn,
.wall-tile.shown .tile-top .icon-btn,
.wall-tile.shown .seek,
.wall-tile.shown .tile-controls .icon-btn,
.wall-tile.shown .tile-controls .text-btn,
.wall-tile.shown .tile-controls .tile-menu-btn,
.wall-tile.shown .tile-controls .tile-volume {
    pointer-events: auto;
}
.tile-top {
    top: 0;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 8px 24px 10px;
    background-image: linear-gradient(to bottom, oklch(0 0 0 / 0.7), oklch(0 0 0 / 0));
}
.tile-bottom {
    bottom: 0;
    display: flex;
    flex-direction: column;
    padding: 28px 10px 6px;
    background-image: linear-gradient(to top, oklch(0 0 0 / 0.8), oklch(0 0 0 / 0));
}
.tile-actions {
    display: flex;
    flex: none;
    align-items: center;
    gap: 8px;
}
.tile-controls {
    display: flex;
    align-items: center;
    gap: 4px;
    height: 36px;
}
.tile-volume.tile-volume {
    --zui-color-muted: oklch(1 0 0 / 0.3);
    width: 84px;
    flex: none;
    margin: 0 8px 0 2px;
}
.tile-behind,
.tile-catch-up {
    font-variant-numeric: tabular-nums;
}
.tile-behind {
    font-size: calc(13px * var(--text));
    line-height: calc(14px * var(--text));
    color: var(--ink);
    margin: 0 4px;
    white-space: nowrap;
}
.text-btn.tile-lag.tile-lag {
    flex-direction: row;
    font-variation-settings: "wght" 400, "wdth" 100;
    font-weight: 400;
    margin: 0;
    padding: 0 6px;
}
.tile-live {
    display: flex;
    align-items: center;
    gap: 6px;
    margin: 0 6px;
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.tile-live__dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background-color: var(--red);
}
.icon-btn {
    width: 32px;
    height: 32px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 0;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink);
}
.icon-btn .icon {
    width: 18px;
    height: 18px;
}
.icon-btn .icon-close {
    width: 14px;
    height: 14px;
}
.icon-btn:hover,
.text-btn:hover {
    background-color: oklch(1 0 0 / 0.18);
}
.text-btn {
    height: calc(28px + var(--text-room));
    flex: none;
    display: inline-flex;
    align-items: center;
    padding: 0 9px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink);
    font-size: calc(13px * var(--text));
    /* Archivo's own line is 14.14px high. That fraction is rounded away twice, which
       put the text more than a pixel too high in the button. */
    line-height: calc(14px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    white-space: nowrap;
}
.text-btn.clicked:hover {
    background-color: transparent;
}
.text-btn.on,
.text-btn.on:hover {
    background-color: var(--ink);
    color: var(--paper);
}
.wall-tile.compact .tile-volume.tile-volume,
.wall-tile.snug .tile-solo,
.wall-tile.snug .tile-live__word,
.wall-tile.tiny .tile-extra,
.wall-tile.tiny .tile-live,
.wall-tile.mite .stream-title {
    display: none;
}
.tile-primary {
    gap: 6px;
}
.wall-tile.compact .tile-primary,
.wall-tile.compact .tile-skip,
.wall-tile.compact .tile-catch-up {
    width: 32px;
    padding: 0;
    justify-content: center;
}
.tile-primary .icon,
.tile-skip .icon,
.tile-catch-up .icon {
    width: 16px;
    height: 16px;
}
.wall-tile.mite .icon-btn,
.wall-tile.mite .tile-menu-btn,
.wall-tile.mite .tile-primary,
.wall-tile.mite .tile-skip,
.wall-tile.mite .tile-catch-up {
    width: 26px;
    height: 26px;
}
.wall-tile.tiny .tile-controls {
    gap: 0;
}
.wall-tile.mite .tile-controls {
    height: 26px;
}
.wall-tile.mite .tile-behind {
    font-size: calc(11px * var(--text));
    margin: 0 2px;
}
.wall-tile.mite .tile-primary .icon,
.wall-tile.mite .tile-skip .icon,
.wall-tile.mite .tile-catch-up .icon,
.wall-tile.mite .tile-menu-btn .icon,
.wall-tile.mite .icon-btn .icon {
    width: 14px;
    height: 14px;
}
.tile-top .avatar {
    width: 36px;
    height: 36px;
}
.wall-tile.tiny .tile-top .avatar {
    width: 24px;
    height: 24px;
    font-size: 10px;
}
.wall-tile.mite .tile-top .avatar {
    width: 20px;
    height: 20px;
    font-size: 9px;
}
.wall-tile.tiny .tile-top {
    padding: 4px 4px 16px 8px;
}
.wall-tile.tiny .tile-bottom {
    padding: 16px 4px 2px;
}

/* The bar is easy to hit, and the line in it stays thin. */
.seek {
    height: 18px;
    display: flex;
    align-items: center;
    margin: 0 4px;
}
.seek__track {
    position: relative;
    width: 100%;
    height: 4px;
    border-radius: 2px;
    background-color: oklch(1 0 0 / 0.3);
}
.seek:hover .seek__track,
.seek.dragging .seek__track {
    height: 6px;
}
.seek__played {
    position: absolute;
    left: 0;
    top: 0;
    bottom: 0;
    border-radius: 2px;
    background-color: var(--red);
}
/* A part without sound, played or not. A short one can still be seen. */
.seek__silent {
    position: absolute;
    top: 0;
    bottom: 0;
    min-width: 2px;
    background-color: var(--yellow);
}
.seek__thumb {
    position: absolute;
    top: 50%;
    width: 14px;
    height: 14px;
    margin: -7px 0 0 -7px;
    border-radius: 50%;
    background-color: var(--ink);
    opacity: 0;
}
.seek:hover .seek__thumb,
.seek.dragging .seek__thumb {
    opacity: 1;
}
.seek__bubble {
    position: absolute;
    bottom: 14px;
    width: 160px;
    margin-left: -80px;
    display: flex;
    justify-content: center;
    pointer-events: none;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
}

/* What a stream is, at the top of its picture. */
.stream-info {
    min-width: 0;
    flex: 1 1 auto;
    display: flex;
    flex-direction: column;
    gap: 2px;
}
.stream-title,
.stream-meta {
    display: block;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
.stream-title {
    font-size: calc(14px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
}
.stream-meta {
    font-size: calc(12.5px * var(--text));
    color: var(--ink-2);
}
.stream-name {
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
}
.wall-actions {
    flex: none;
    display: flex;
    align-items: center;
    gap: 4px;
}
.bar-btn .icon {
    width: 16px;
    height: 16px;
}
.bar-btn.bar-btn {
    flex: none;
    gap: 6px;
    height: calc(32px + var(--text-room));
    padding: 0 11px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--raised);
    color: var(--ink);
    font-size: calc(13px * var(--text));
}
.follow-btn {
    /* As wide as "Following", so that a click does not move it. A change of
       width with a change of color also leaves a strip of the old one. */
    min-width: 84px;
    flex: none;
}
.tile-menu-btn.tile-menu-btn {
    width: 32px;
    height: 32px;
    flex: none;
    padding: 0;
    border-radius: 6px;
    color: var(--ink);
}
.tile-menu-btn.tile-menu-btn:hover {
    background-color: oklch(1 0 0 / 0.18);
}
.tile-menu-btn .icon {
    width: 18px;
    height: 18px;
}
.player-menu.player-menu {
    width: calc(300px + 8 * var(--text-room));
    padding: 6px;
    border-radius: 10px;
}
.menu-page,
.menu-choices {
    display: flex;
    flex-direction: column;
}
.menu-choices {
    max-height: 300px;
    overflow-y: auto;
}
.menu-row,
.menu-back,
.menu-choice,
.menu-slider {
    display: flex;
    align-items: center;
    flex: none;
    gap: 10px;
    height: calc(38px + var(--text-room));
    padding: 0 10px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink);
    font-size: calc(13.5px * var(--text));
}
.menu-row:hover,
.menu-back:hover,
.menu-choice:hover {
    background-color: oklch(1 0 0 / 0.08);
}
.menu-row .icon,
.menu-back .icon,
.menu-tick .icon {
    width: 16px;
    height: 16px;
    flex: none;
}
.menu-label {
    flex: none;
    white-space: nowrap;
}
.menu-value {
    flex: 1 1 0;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
    text-align: right;
    color: var(--ink-3);
}
.menu-row .menu-next {
    color: var(--ink-3);
}
.menu-back {
    margin-bottom: 4px;
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
}
.menu-tick {
    width: 16px;
    height: 16px;
    flex: none;
}
.menu-dot {
    width: 14px;
    height: 14px;
    flex: none;
    border-radius: 50%;
}
.menu-sync {
    display: flex;
    align-items: center;
    flex: none;
    gap: 8px;
    height: calc(38px + var(--text-room));
    padding: 0 6px 0 10px;
    color: var(--ink);
    font-size: calc(13.5px * var(--text));
}
.menu-colors {
    display: flex;
    flex: none;
}
.menu-color {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 26px;
    padding: 0;
    border: 2px solid transparent;
    border-radius: 50%;
    background-color: transparent;
}
.menu-color:hover {
    background-color: oklch(1 0 0 / 0.14);
}
.menu-color.chosen {
    border-color: var(--ink);
}
.menu-note.menu-note--row {
    padding-top: 0;
}
.menu-choice__label {
    flex: 0 1 auto;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
.menu-note {
    padding: 8px 10px 6px;
    font-size: calc(12.5px * var(--text));
    line-height: 1.4;
    color: var(--ink-3);
}
.part-back,
.part-moment,
.part-save {
    display: flex;
    align-items: center;
    flex: none;
    gap: 10px;
    height: calc(42px + var(--text-room));
    padding: 0 10px;
    font-size: calc(13.5px * var(--text));
}
.part-back .menu-label,
.part-moment .menu-label {
    width: calc(40px * var(--text));
    flex: none;
}
.part-back {
    gap: 6px;
}
.part-back .btn {
    flex: 1 1 0;
    min-width: 0;
    padding: 0;
    font-size: calc(12.5px * var(--text));
}
.app .part-time,
.part-time.part-time {
    flex: 1 1 0;
    min-width: 0;
    width: auto;
    height: calc(30px + var(--text-room));
}
.menu-note.s-problem {
    color: var(--warn-fg);
}
.menu-slider .menu-label {
    width: calc(56px * var(--text));
}
.menu-fader.menu-fader {
    flex: 1 1 0;
    min-width: 0;
}
.menu-amount {
    width: calc(62px * var(--text));
    flex: none;
    text-align: right;
    white-space: nowrap;
    color: var(--ink-3);
}
.add-pop.add-pop {
    width: calc(380px + 8 * var(--text-room));
    padding: 6px;
    border-radius: 10px;
}
.add-list {
    display: flex;
    flex-direction: column;
}
.add-list {
    max-height: 480px;
    overflow-y: auto;
}
.add-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 8px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink);
}
.add-line {
    display: flex;
    align-items: center;
}
.add-line .add-row {
    flex: 1;
    min-width: 0;
}
.add-row.disabled {
    opacity: 0.5;
}
.add-row:hover {
    background-color: var(--raised);
}
.add-row__text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
}
.add-row__name,
.add-row__game {
    display: block;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
.add-row__name {
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.add-row__game,
.add-row__viewers {
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
}
.pop-empty {
    padding: 8px;
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
}

/* The field that opens a channel by its name. */
.open-channel {
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-width: 420px;
}
.add-list .open-channel {
    padding: 6px 8px 8px;
}
.open-channel__form {
    display: flex;
    align-items: center;
    gap: 8px;
}
.app .open-channel__input {
    flex: 1;
    min-width: 90px;
    width: auto;
}
.open-channel__status {
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
}

/* The live channels, while nothing is being watched. */
.live-picker {
    flex: 1;
    min-height: 0;
    background-color: var(--paper);
}
.live-picker .zui-scroll-area__viewport {
    overflow-x: hidden;
}
.live-picker-body {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 22px 24px;
}
.live-picker-title {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    font-size: calc(20px * var(--text));
}
.live-picker-empty {
    font-size: calc(13.5px * var(--text));
    color: var(--ink-3);
}
.live-picker-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 18px 14px;
}
.pick {
    width: 240px;
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 2px;
    padding: 0;
    border: 0;
    background-color: transparent;
    color: var(--ink);
}
.pick-art {
    position: relative;
    height: 135px;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: 8px;
    margin-bottom: 6px;
    border: 2px solid transparent;
}
.pick:hover .pick-art {
    border-color: var(--ink);
}
.pick-preview {
    position: absolute;
    left: 0;
    top: 0;
    width: 100%;
    height: 100%;
    border-radius: 6px;
    object-fit: cover;
}
.pick-about {
    display: flex;
    align-items: flex-start;
    gap: 10px;
}
.pick-about .avatar {
    width: 34px;
    height: 34px;
    flex: none;
    margin-top: 2px;
    font-size: 13px;
}
.pick-text {
    flex: 1 1 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    /* Not flex-start: that makes a long title as wide as its text. */
    align-items: stretch;
    text-align: left;
}
.pick-viewers {
    position: absolute;
    left: 8px;
    bottom: 8px;
    padding: 1px 6px;
    border-radius: 4px;
    font-size: calc(12px * var(--text));
    background-color: oklch(0 0 0 / 0.6);
}
.pick-watch {
    display: flex;
    flex-direction: column;
    gap: 2px;
    width: 100%;
    padding: 0;
    border: 0;
    background-color: transparent;
    color: var(--ink);
}
.pick-watch:hover .pick-art {
    border-color: var(--ink);
}
.pick-open {
    display: flex;
    gap: 6px;
    margin-top: 6px;
}
.pick-open.under-text {
    padding-left: 44px;
}
.vod-mark {
    position: absolute;
    left: 8px;
    top: 8px;
    padding: 1px 6px;
    border-radius: 4px;
    font-size: calc(12px * var(--text));
    background-color: oklch(0 0 0 / 0.6);
}
.vod-watched {
    position: absolute;
    left: 8px;
    right: 8px;
    bottom: 2px;
    height: 3px;
    border-radius: 2px;
    background-color: oklch(1 0 0 / 0.3);
}
.vod-watched__part {
    height: 100%;
    border-radius: 2px;
    background-color: var(--red);
}
.vod-opening {
    position: relative;
    padding: 4px 10px;
    border-radius: 4px;
    font-size: calc(13px * var(--text));
    background-color: oklch(0 0 0 / 0.7);
}
.vods-head {
    display: flex;
    align-items: center;
    gap: 10px;
}
.vods-failed {
    display: flex;
    align-items: center;
    gap: 12px;
}
.vods-problem {
    font-size: calc(13px * var(--text));
    color: var(--error-fg);
}
.vods-note {
    font-size: calc(12.5px * var(--text));
    color: var(--ink-3);
}
.offline-list {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 14px;
}
.offline-channel {
    flex: none;
    display: flex;
    align-items: center;
    gap: 9px;
    width: 380px;
    padding: 6px 10px;
}
.chat-moment {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 6px 12px;
    font-size: calc(12.5px * var(--text));
    color: var(--ink-3);
    border-bottom: 1px solid var(--line);
}
.chat-moment__switch {
    padding: 2px 6px;
    border: 0;
    border-radius: 5px;
    background-color: transparent;
    color: var(--ink);
    font-size: calc(12.5px * var(--text));
}
.chat-moment__switch:hover {
    background-color: oklch(1 0 0 / 0.12);
}
.past-chat .chat-msg-actions {
    display: none;
}
.chat-head .chat-search-btn.on {
    color: var(--ink);
    background-color: oklch(1 0 0 / 0.12);
}
.search-form {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 12px;
    border-bottom: 1px solid var(--line);
}
.search-fields {
    display: flex;
    gap: 6px;
}
.app .search-input {
    flex: 3;
    min-width: 0;
    height: calc(32px + var(--text-room));
    font-size: calc(13px * var(--text));
}
.app .search-from {
    flex: 2;
}
.found-scroll {
    flex: 1;
    min-height: 0;
}
.found-list {
    display: flex;
    flex-direction: column;
    padding: 4px 0 10px;
}
.found-day {
    padding: 6px 12px 2px;
    font-size: calc(11.5px * var(--text));
    color: var(--ink-3);
}
.found-step {
    display: block;
    padding: 0 12px 3px;
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
}
.pick-name,
.pick-line {
    display: block;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
.pick-name {
    font-size: calc(14px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.pick-line {
    font-size: calc(12.5px * var(--text));
    color: var(--ink-3);
}

/* Full screen is the wall alone. The chat comes back beside it on request. */
.app.immersive .topbar,
.app.immersive .chat-dock,
.watch-wrap.picking .chat-dock,
.app.chat-closed .chat-dock {
    display: none;
}
.app.immersive.chat-open .chat-dock {
    display: flex;
}
/* The mini player is the focused stream alone. */
.app.mini .topbar,
.app.mini .error,
.app.mini .banner,
.app.mini .chat-dock,
.app.mini .tile-solo {
    display: none;
}
.app.mini .wall-tile .tile-volume.tile-volume {
    display: flex;
    width: 56px;
}
.app.mini .tile-controls {
    gap: 2px;
}
.app.mini .text-btn {
    padding: 0 6px;
}
/* The settings menu has the volume too. */
@media (max-width: 400px) {
    .app.mini .wall-tile .tile-volume.tile-volume {
        display: none;
    }
}
@media (max-width: 330px) {
    .player-menu.player-menu {
        width: calc(100vw - 12px);
    }
}
/* The settings menu would not fit any more. */
@media (max-width: 240px) {
    .app.mini .wall-tile .tile-top {
        justify-content: flex-end;
    }
    .app.mini .wall-tile .tile-top .avatar,
    .app.mini .wall-tile .stream-info,
    .app.mini .wall-tile .tile-actions,
    .app.mini .wall-tile .tile-skip,
    .app.mini .wall-tile .tile-menu-btn.tile-menu-btn {
        display: none;
    }
}
/* The settings menu stays inside a window this low, and scrolls. */
@media (max-height: 400px) {
    .player-menu.player-menu {
        max-height: calc(100vh - 52px);
        overflow-y: auto;
    }
    .menu-choices {
        max-height: calc(100vh - 110px);
    }
}
.app.mini .tile-bottom {
    padding: 28px 6px 2px;
}
.mini-ended {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    font-size: calc(14px * var(--text));
    color: var(--ink);
}
.app.immersive.controls-idle .wall-wrap,
.app.mini.controls-idle .wall-wrap {
    cursor: none;
}

/* ============ Chat ============ */
/* Close to Twitch's own: one dense paragraph a message, no boxes, and the
   actions over a message only while the pointer is on it. */
/* Its width is the layout's: it takes what the videos leave at its side. */
.chat-dock {
    flex: none;
    width: 340px;
    border-left: 1px solid var(--line-2);
    background-color: var(--panel);
    display: flex;
    flex-direction: column;
    min-height: 0;
    overflow: hidden;
}
.chat-head {
    flex: none;
    min-height: 40px;
    padding: 4px 4px 4px 12px;
    border-bottom: 1px solid var(--line-2);
    display: flex;
    align-items: flex-start;
    gap: 0;
}
.chat-head .strip-add,
.chat-head .icon-btn {
    color: var(--ink-3);
}
.chat-title {
    flex: 1;
    line-height: 32px;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.chat-pills {
    position: relative;
    flex: 1;
    min-width: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 2px;
    max-height: 152px;
    overflow-y: auto;
}
.chat-pill {
    height: calc(28px + var(--text-room));
    padding: 0 9px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink-3);
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    display: inline-flex;
    gap: 6px;
    align-items: center;
}
.chat-pill:hover {
    color: var(--ink);
}
.chat-pill.on {
    color: var(--ink);
}
/* Over the pill that marks the open chat. */
.chat-tab {
    flex: none;
    max-width: 100%;
    position: relative;
    display: flex;
    align-items: center;
}
.chat-pill.offline .pill-dot {
    border: 1px solid var(--ink-3);
}
.chat-pill__close {
    width: 20px;
    height: 20px;
    margin-left: -4px;
    margin-right: 4px;
    padding: 0;
    border: 0;
    border-radius: 5px;
    background-color: transparent;
    color: var(--ink-3);
    display: flex;
    align-items: center;
    justify-content: center;
}
.chat-pill__close:hover {
    background-color: oklch(1 0 0 / 0.12);
    color: var(--ink);
}
.chat-pill__close .icon {
    width: 10px;
    height: 10px;
}
.pill-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex: none;
}
.chat-body {
    position: relative;
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
}
.chat-scroll {
    position: relative;
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
}
.chat-messages {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 6px 0;
    display: flex;
    flex-direction: column;
}
.chat-newest {
    position: absolute;
    left: 50%;
    bottom: 8px;
    width: calc(220px * var(--text));
    margin-left: calc(-110px * var(--text));
    height: calc(30px + var(--text-room));
    display: flex;
    align-items: center;
    justify-content: center;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--raised);
    color: var(--ink);
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
}
.chat-newest.hidden {
    display: none;
}
.chat-empty {
    padding: 18px 12px;
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
    text-align: center;
}
.chat-composer {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 8px 10px 10px;
}
.app .chat-input {
    width: 100%;
    height: calc(38px + var(--text-room));
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 6px;
    color: var(--ink);
    padding: 8px 11px;
    font-size: calc(13.5px * var(--text));
}
/* The message box: identity on the left, the text, Bits on the right. */
.message-box {
    display: flex;
    align-items: center;
    gap: 2px;
    height: calc(38px + var(--text-room));
    padding: 0 4px;
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 6px;
}
.message-box:focus-within {
    border: 1px solid oklch(0.70 0.17 295);
}
.app .message-input {
    flex: 1 1 0;
    min-width: 0;
    height: calc(34px + var(--text-room));
    background-color: transparent;
    border: 0;
    box-shadow: none;
    outline: none;
    color: var(--ink);
    padding: 7px 5px;
    font-size: calc(13.5px * var(--text));
}
/* The box around it shows the focus. */
.app .message-input.message-input:focus-visible {
    border: 0;
    box-shadow: none;
    outline: none;
}
.app .box-btn {
    flex: none;
    width: 30px;
    height: 30px;
    min-width: 0;
    padding: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 0;
    border-radius: 5px;
    color: var(--ink-2);
}
.app .box-btn:hover {
    background-color: var(--raised);
    color: var(--ink);
}
.box-btn .icon {
    width: 18px;
    height: 18px;
}
.box-badge {
    width: 18px;
    height: 18px;
}
/* What the message box sends instead of a plain message. */
.tray {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 6px 10px 0;
    padding: 8px;
    border-radius: 8px;
    background-color: var(--raised);
}
.tray .reward-art {
    width: 34px;
    height: 34px;
    border-radius: 6px;
}
.tray .reward-art image {
    width: 22px;
    height: 22px;
}
.tray-giant {
    flex: none;
    width: 34px;
    height: 34px;
    object-fit: contain;
}
.tray-bits {
    flex: none;
    width: 22px;
    height: 22px;
    margin: 6px;
    color: oklch(0.75 0.15 295);
}
.tray-about {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
    font-size: calc(12.5px * var(--text));
    line-height: calc(17px * var(--text));
}
.tray-line {
    display: flex;
    gap: 8px;
}
.tray-title {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.tray-cost {
    flex: none;
    font-size: calc(13px * var(--text));
    color: var(--ink-2);
}
.tray-note,
.tray-problem {
    color: var(--ink-2);
}
/* The menus that open over the message box. */
.chat-menu.chat-menu {
    width: calc(316px + 4 * var(--text-room));
    padding: 12px;
    border-radius: 10px;
}
.identity,
.cheer-menu {
    display: flex;
    flex-direction: column;
    gap: 8px;
    font-size: calc(13px * var(--text));
}
.chat-menu-top {
    display: flex;
    align-items: center;
    gap: 6px;
}
.chat-menu-title {
    font-size: calc(14px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-menu-head {
    margin-top: 4px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-menu-label,
.chat-menu-note {
    color: var(--ink-2);
    line-height: calc(18px * var(--text));
}
.identity-preview {
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 9px 10px;
    border-radius: 6px;
    background-color: var(--dark-3);
    font-size: calc(14px * var(--text));
}
.identity-worn {
    width: 18px;
    height: 18px;
}
.identity-own {
    display: flex;
    align-items: center;
    justify-content: space-between;
}
.badge-grid,
.identity-colors {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
}
.badge-grid {
    flex: none;
    max-height: 114px;
    overflow-y: auto;
}
.badge-choice {
    overflow: hidden;
    width: 34px;
    height: 34px;
    padding: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 2px solid transparent;
    border-radius: 6px;
    background-color: var(--dark-3);
    color: var(--ink-3);
}
.badge-choice image {
    width: 20px;
    height: 20px;
}
.badge-choice:hover {
    background-color: var(--raised);
}
.badge-choice.picked {
    border: 2px solid oklch(0.70 0.17 295);
}
.swatch {
    width: 28px;
    height: 28px;
    padding: 0;
    border: 2px solid transparent;
    border-radius: 14px;
}
.swatch:hover {
    border: 2px solid var(--ink-3);
}
.swatch.picked {
    border: 2px solid var(--ink);
}
.cheer-amounts {
    display: flex;
    gap: 5px;
}
.cheer-amount {
    flex: 1 1 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 3px;
    padding: 7px 0;
    border: 0;
    border-radius: 6px;
    background-color: var(--dark-3);
    font-size: calc(12.5px * var(--text));
}
.cheer-amount image {
    width: 34px;
    height: 34px;
}
.cheer-amount:hover,
.cheer-theme:hover,
.cheer-theme-row:hover {
    background-color: var(--raised);
}
/* The pictures' own size would make the menu scroll. */
.cheer-menu {
    overflow: hidden;
}
.cheer-amounts,
.cheer-other,
.cheer-theme-row {
    flex: none;
}
.cheer-other {
    overflow: hidden;
    display: flex;
    align-items: center;
    gap: 6px;
}
.chat-menu .cheer-input {
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 6px;
    overflow: hidden;
    flex: 1 1 0;
    min-width: 0;
    height: calc(32px + var(--text-room));
    font-size: calc(13px * var(--text));
}
.cheer-theme-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 8px;
    border: 0;
    border-radius: 6px;
}
.cheer-theme-row image {
    width: 24px;
    height: 24px;
}
.cheer-themes {
    flex: none;
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    max-height: 300px;
    overflow-y: auto;
}
.cheer-theme {
    width: calc(68px * var(--text));
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 2px;
    padding: 6px 2px;
    border: 2px solid transparent;
    border-radius: 6px;
}
.cheer-theme.picked {
    border: 2px solid oklch(0.70 0.17 295);
}
.cheer-theme image {
    width: 34px;
    height: 34px;
}
.cheer-theme-name {
    max-width: 60px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: calc(11px * var(--text));
    color: var(--ink-2);
}
.effect-choices {
    display: flex;
    flex-direction: column;
    gap: 8px;
}
.effect-choice {
    border: 0;
    border-radius: 8px;
    text-align: left;
}
/* Messages sent with an effect, as Twitch draws them. */
.chat-effect {
    position: relative;
}
.effect-party,
.effect-rainbow,
.effect-cosmic {
    border-radius: 8px;
}
.chat-effect.effect-party,
.chat-effect.effect-rainbow,
.chat-effect.effect-cosmic {
    margin: 4px 0;
}
.effect-party .chat-msg-line,
.effect-rainbow .chat-msg-line,
.effect-cosmic .chat-msg-line,
.effect-text {
    display: block;
    padding: 8px 10px;
    border-radius: 6px;
    background-color: #18181b;
}
.effect-party {
    padding: 30px 10px 5px;
    background-image: linear-gradient(90deg, #3866dd, #ff4c5b);
}
.effect-rainbow {
    padding: 3px;
    background-image: linear-gradient(90deg, #b23ff8, #38a7ca, #3cc890, #b23ff8);
    background-size: 200% 100%;
    animation: effect-rainbow 4s linear infinite;
}
.effect-cosmic {
    padding: 18px 10px;
    background-color: #1b0b3d;
    background-image: radial-gradient(circle at 20% 30%, #7a2fd0, transparent 55%), radial-gradient(circle at 80% 70%, #b03fb8, transparent 50%), radial-gradient(circle at 55% 10%, #2f56c8, transparent 45%);
}
@keyframes effect-rainbow {
    from { background-position: 0% 0; }
    to { background-position: 200% 0; }
}
.effect-fall {
    position: absolute;
    top: 0;
    left: 6px;
    right: 6px;
    height: 30px;
    overflow: hidden;
}
.effect-fall image {
    position: absolute;
    top: 0;
    width: 20px;
    height: 20px;
    object-fit: contain;
    animation: effect-fall 3s linear infinite both;
}
@keyframes effect-fall {
    from { transform: translateY(-22px); }
    to { transform: translateY(32px); }
}
.giant-emote {
    display: block;
    width: 100%;
    padding: 4px 0;
}
.giant-emote image {
    width: 112px;
    height: 112px;
    object-fit: contain;
}
.chat-composer {
    position: relative;
}
.emote-btn {
    flex: none;
    width: 30px;
    height: 30px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 0;
    border-radius: 5px;
    background-color: transparent;
    color: var(--ink-2);
}
.emote-btn:hover,
.emote-btn.open {
    background-color: var(--raised);
    color: var(--ink);
}
.emote-btn .icon {
    width: 18px;
    height: 18px;
}
.room-modes {
    font-size: calc(12px * var(--text));
    color: var(--ink-3);
}
.suggestions {
    position: absolute;
    left: 10px;
    right: 10px;
    bottom: 100%;
    z-index: 4;
    display: flex;
    flex-direction: column;
    padding: 4px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--panel);
    box-shadow: 0 6px 20px oklch(0 0 0 / 0.5);
}
.suggestion {
    display: flex;
    align-items: center;
    gap: 8px;
    height: calc(32px + var(--text-room));
    padding: 0 8px;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    color: var(--ink);
    font-size: calc(13px * var(--text));
}
.suggestion:hover,
.suggestion.on {
    background-color: var(--raised);
}
.suggestion-picture {
    width: 26px;
    height: 26px;
    object-fit: contain;
}
.picker {
    flex: 0 1 320px;
    min-height: 0;
    max-height: 60%;
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 8px 10px 0;
    border-top: 1px solid var(--line);
    background-color: var(--panel);
}
.app .picker-search {
    flex: none;
    width: 100%;
    height: calc(34px + var(--text-room));
    font-size: calc(13px * var(--text));
}
.picker-list {
    flex: 1;
    min-height: 0;
}
.picker-empty {
    padding: 6px 2px;
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
}
.picker-row {
    display: flex;
    height: 42px;
}
.picker-row.picker-title {
    height: calc(30px + var(--text-room));
    align-items: center;
    font-family: BrandFont, Chillax, sans-serif;
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
}
.picker-emote {
    width: 42px;
    height: 42px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 0;
    border-radius: 6px;
    background-color: transparent;
    overflow: hidden;
}
.picker-emote:hover {
    background-color: var(--raised);
}
.picker-emote image {
    width: 34px;
    height: 34px;
    object-fit: contain;
}
.thread-follow {
    gap: 5px;
}
.thread-follow.on {
    color: oklch(0.78 0.13 300);
}
.thread-follow .icon {
    width: 14px;
    height: 14px;
}
.composer-row {
    display: flex;
    align-items: center;
    gap: 8px;
    min-height: 30px;
}
.chat-send {
    border: 0;
    background-color: oklch(0.55 0.22 295);
    color: var(--ink);
    border-radius: 6px;
    padding: 0 13px;
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    height: calc(30px + var(--text-room));
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex: none;
}
.chat-send:hover {
    background-color: oklch(0.50 0.22 295);
}
.chat-send.disabled {
    opacity: 0.45;
}
/* One line high: an item that does not fit wraps below it, out of sight. */
.points-bar {
    flex: 1 1 0;
    display: flex;
    flex-wrap: wrap;
    align-content: flex-start;
    height: calc(28px + var(--text-room));
    min-width: 0;
    margin-left: -4px;
    overflow: hidden;
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
}
.pb-icon {
    width: 18px;
    height: 18px;
}
.pb-points,
.pb-bits-icon {
    width: 18px;
    height: 18px;
    color: oklch(0.78 0.13 300);
}
.pb-balance {
    color: var(--ink);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.pb-item {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: calc(28px + var(--text-room));
    padding: 0 4px;
    white-space: nowrap;
}
.pb-open {
    border: 0;
    border-radius: 6px;
    background-color: transparent;
}
.pb-open:hover,
.pb-open.open {
    background-color: var(--raised);
}
.rewards {
    flex: 0 1 auto;
    min-height: 120px;
    max-height: 60%;
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--line);
    background-color: var(--panel);
}
.rewards-head {
    flex: none;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 8px 6px 12px;
}
.rewards-title {
    font-size: calc(14px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.rewards-back .icon {
    transform: rotate(90deg);
}
.rewards-scroll {
    flex: 1 1 auto;
    min-height: 0;
    max-height: 340px;
}
.rewards-scroll .zui-scroll-area__viewport,
.reward-emotes .zui-scroll-area__viewport {
    overflow-x: hidden;
    overflow-y: auto;
}
.rewards-empty {
    padding: 6px 12px 12px;
    font-size: calc(13px * var(--text));
    color: var(--ink-3);
}
.rewards-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 10px 8px;
    padding: 4px 12px 12px;
}
.reward {
    width: 31%;
    min-width: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 3px;
    padding: 6px 4px;
    border: 0;
    border-radius: 8px;
    background-color: transparent;
    color: var(--ink);
    text-align: center;
}
.reward:hover {
    background-color: var(--raised);
}
.reward.blocked .reward-art,
.reward.blocked .reward-name {
    opacity: 0.5;
}
.reward-art {
    flex: none;
    width: 52px;
    height: 52px;
    border-radius: 8px;
    display: flex;
    align-items: center;
    justify-content: center;
}
.reward-art image {
    width: 30px;
    height: 30px;
}
.reward-cost {
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.reward-name {
    display: block;
    width: 100%;
    max-height: calc(48px * var(--text));
    overflow: hidden;
    font-size: calc(12px * var(--text));
    line-height: calc(16px * var(--text));
    color: var(--ink-2);
}
.reward-why {
    font-size: calc(11.5px * var(--text));
    color: var(--warn-fg);
}
.reward-detail {
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding: 4px 12px 12px;
}
.reward-top {
    display: flex;
    align-items: flex-start;
    gap: 12px;
}
.reward-about {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
}
.reward-heading {
    font-size: calc(14px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.reward-prompt {
    font-size: calc(13px * var(--text));
    line-height: calc(18px * var(--text));
    color: var(--ink-2);
}
.reward-emotes {
    max-height: 170px;
    min-height: 40px;
}
.reward-emote-grid,
.reward-modifiers {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
}
.reward-emote {
    min-width: 40px;
    height: 40px;
    padding: 0 5px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 1px solid transparent;
    border-radius: 6px;
    background-color: var(--dark-3);
}
.reward-emote image {
    width: 28px;
    height: 28px;
}
.reward-emote:hover {
    background-color: var(--raised);
}
.reward-emote.picked,
.reward-modifiers .picked {
    border: 1px solid oklch(0.70 0.17 295);
    color: var(--ink);
}
.reward-emote-name {
    font-size: calc(11.5px * var(--text));
    color: var(--ink-2);
}
.reward-refused {
    font-size: calc(13px * var(--text));
    color: var(--error-fg);
}
.reward-done {
    font-size: calc(13px * var(--text));
    color: var(--ok-fg);
}
.reward-redeem {
    justify-content: center;
    height: calc(34px + var(--text-room));
}
.pb-streak {
    color: var(--ink-2);
}
.pb-claim {
    flex: none;
    width: 30px;
    height: 30px;
    border: 0;
    border-radius: 6px;
    background-color: oklch(0.80 0.17 155);
    color: var(--paper);
    display: inline-flex;
    align-items: center;
    justify-content: center;
}
.pb-claim .icon {
    width: 18px;
    height: 18px;
}
.chat-msg-list {
    display: flex;
    flex-direction: column;
}
/* The bar always has its place: lines must not wrap anew when it comes. */
.chat-messages .zui-scroll-area__viewport {
    overflow-y: scroll;
}
/* While the list follows its newest row, only the reader moves it up. */
.chat-messages.following .zui-scroll-area__viewport {
    overflow-anchor: none;
}
.chat-row {
    display: block;
    flex: none;
}
/* Where rows are that are not built. */
.chat-gap {
    display: block;
    flex: none;
    overflow-anchor: none;
}
/* What is in a row can be built again, so the row itself is what anchors. */
.chat-row-content {
    overflow-anchor: none;
}
.chat-msg {
    position: relative;
    display: flex;
    flex-direction: column;
    padding: 3px 12px;
}
.chat-msg:hover {
    z-index: 1;
    background-color: oklch(1 0 0 / 0.06);
}
.chat-msg.hl-mention,
.chat-msg.hl-announcement,
.chat-msg.hl-event,
.chat-msg.hl-points,
.chat-msg.hl-first {
    border-left: 3px solid;
    padding-left: 5px;
}
.chat-msg.hl-mention {
    border-left-color: #f0484e;
    background-color: oklch(0.45 0.16 25 / 0.3);
}
.chat-msg.hl-announcement {
    border-left-color: #9146ff;
    background-color: oklch(0.5 0.05 290 / 0.18);
}
.chat-msg.hl-event {
    border-left-color: #9146ff;
    background-color: oklch(0.45 0.14 295 / 0.22);
}
.chat-msg.hl-points {
    border-left-color: #adadb8;
    background-color: oklch(1 0 0 / 0.05);
}
.chat-msg.hl-first {
    border-left-color: #2fd19a;
    background-color: oklch(0.55 0.11 165 / 0.2);
}
.chat-notice {
    display: block;
    font-size: calc(11.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
}
.chat-gift {
    display: flex;
    gap: 7px;
    font-size: calc(12.5px * var(--text));
    line-height: calc(18px * var(--text));
    color: var(--ink-2);
}
.gift-icon {
    width: 15px;
    height: 15px;
    margin-top: 1px;
    flex: none;
}
.gift-text {
    display: block;
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
}
.gift-name {
    color: var(--ink);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-gift.whole {
    font-size: calc(13px * var(--text));
    color: var(--ink);
}
.chat-gift.whole .gift-icon {
    width: 24px;
    height: 24px;
}
.chat-sender.painted {
    --zgui-text-fill: background;
    display: inline-block;
    /* ZGUI sits an inline-block high of the baseline its text should share. */
    vertical-align: -1px;
}
.chat-msg.deleted {
    opacity: 0.45;
}
.chat-msg.undelivered .chat-msg-line,
.chat-msg.undelivered .chat-reply-quote {
    opacity: 0.55;
}
.chat-undelivered {
    display: block;
    font-size: calc(12px * var(--text));
    line-height: calc(18px * var(--text));
    color: #ff8280;
}
.chat-undelivered.held {
    color: var(--warn-fg);
}
.chat-msg.action .chat-sender {
    font-style: italic;
}
/* One inline flow: the name, badges, words and emotes wrap as a paragraph. */
.chat-msg-line {
    display: block;
    user-select: text;
    overflow-wrap: anywhere;
    font-size: calc(13px * var(--text));
    line-height: calc(20px * var(--text));
}
.chat-time {
    color: var(--ink-3);
    font-size: calc(11.5px * var(--text));
    margin-right: 5px;
}
.chat-badge {
    font-size: calc(8.5px * var(--text));
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.03em;
    color: var(--paper);
    background-color: var(--ink-3);
    border-radius: 3px;
    padding: 1px 4px;
    margin-right: 4px;
}
.chat-badge.round {
    border-radius: 999px;
}
.chat-sender {
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
/* A name that opens the card about whose it is. */
.chat-sender.opens,
.chat-mention.opens {
    cursor: pointer;
}
.chat-sender.opens:hover,
.chat-mention.opens:hover {
    text-decoration: underline;
}
.chat-colon {
    color: var(--ink);
    margin-right: 5px;
}
/* Without a box of its own: ZGUI takes an inline box for unchanged when its line
   wraps anew, and the emotes in it would stay where they were. */
.chat-segments {
    display: contents;
}
.chat-seg {
    display: inline;
}
.chat-emote {
    display: block;
    height: 26px;
    width: auto;
    object-fit: contain;
}
.chat-emote.fx-wide {
    object-fit: fill;
}
/* The emote's box has its final size before the picture arrives. */
.emote-stack {
    position: relative;
    display: inline-block;
    vertical-align: middle;
    height: 26px;
}
.chat-emote-fallback {
    font-size: calc(10px * var(--text));
    white-space: nowrap;
    color: var(--ink-3);
}
/* A zero-width emote overlays its base emote, centered. The stack box is as
   wide as the widest of them, as in Chatterino, so that a wide one covers no
   text beside it. */
.emote-stack .chat-emote.zw {
    position: absolute;
    top: 0;
    left: 50%;
    transform: translateX(-50%);
    pointer-events: none;
}
/* FFZ's effects, ported from its `emotes.js`. The wrapper carries the flips
   and the rainbow, the body one motion and the still filter, so none of them
   replaces another. */
.fx-outer,
.fx-body {
    display: block;
}
.fx-outer {
    margin: 0 auto;
}
.fx-outer.fx-rainbow {
    animation: chatEmoteRainbow 2s linear infinite;
}
@keyframes chatEmoteRainbow {
    0% { filter: hue-rotate(0deg); }
    100% { filter: hue-rotate(360deg); }
}
.fx-appear {
    animation: chatEmoteAppear 3s linear infinite;
}
@keyframes chatEmoteAppear {
    0% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
    19.99% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
    20% { transform: translateX(-18px) scale(0.1, 0.1) translateY(0px); }
    25% { transform: translateX(-16px) scale(0.2, 0.2) translateY(0.6px); }
    30% { transform: translateX(-14px) scale(0.3, 0.3) translateY(-4px); }
    35% { transform: translateX(-12px) scale(0.4, 0.4) translateY(0.6px); }
    40% { transform: translateX(-10px) scale(0.5, 0.5) translateY(-4px); }
    45% { transform: translateX(-8px) scale(0.6, 0.6) translateY(2px); }
    50% { transform: translateX(-6px) scale(0.7, 0.7) translateY(-3px); }
    55% { transform: translateX(-4px) scale(0.8, 0.8) translateY(2px); }
    60% { transform: translateX(-2px) scale(0.9, 0.9) translateY(-3px); }
    65% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    100% { transform: translateX(0px) scale(1, 1) translateY(0px); }
}
.fx-leave {
    animation: chatEmoteLeave 3s linear infinite;
}
@keyframes chatEmoteLeave {
    0% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    39.99% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    40% { transform: translateX(0px) scale(-0.9, 0.9) translateY(-3px); }
    45% { transform: translateX(-2px) scale(-0.8, 0.8) translateY(2px); }
    50% { transform: translateX(-4px) scale(-0.7, 0.7) translateY(-3px); }
    55% { transform: translateX(-6px) scale(-0.6, 0.6) translateY(2px); }
    60% { transform: translateX(-8px) scale(-0.5, 0.5) translateY(-4px); }
    65% { transform: translateX(-10px) scale(-0.4, 0.4) translateY(0.6px); }
    70% { transform: translateX(-12px) scale(-0.3, 0.3) translateY(-4px); }
    75% { transform: translateX(-14px) scale(-0.2, 0.2) translateY(0.6px); }
    80% { transform: translateX(-16px) scale(-0.1, 0.1) translateY(0px); }
    85% { transform: translateX(-18px) scale(-0.01, 0) translateY(0px); }
    100% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
}
.fx-inout {
    animation: chatEmoteInOut 6s linear infinite;
}
@keyframes chatEmoteInOut {
    0% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
    9.995% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
    10% { transform: translateX(-18px) scale(0.1, 0.1) translateY(0px); }
    12.5% { transform: translateX(-16px) scale(0.2, 0.2) translateY(0.6px); }
    15% { transform: translateX(-14px) scale(0.3, 0.3) translateY(-4px); }
    17.5% { transform: translateX(-12px) scale(0.4, 0.4) translateY(0.6px); }
    20% { transform: translateX(-10px) scale(0.5, 0.5) translateY(-4px); }
    22.5% { transform: translateX(-8px) scale(0.6, 0.6) translateY(2px); }
    25% { transform: translateX(-6px) scale(0.7, 0.7) translateY(-3px); }
    27.5% { transform: translateX(-4px) scale(0.8, 0.8) translateY(2px); }
    30% { transform: translateX(-2px) scale(0.9, 0.9) translateY(-3px); }
    32.5% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    50% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    50% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    69.995% { transform: translateX(0px) scale(1, 1) translateY(0px); }
    70% { transform: translateX(0px) scale(-0.9, 0.9) translateY(-3px); }
    72.5% { transform: translateX(-2px) scale(-0.8, 0.8) translateY(2px); }
    75% { transform: translateX(-4px) scale(-0.7, 0.7) translateY(-3px); }
    77.5% { transform: translateX(-6px) scale(-0.6, 0.6) translateY(2px); }
    80% { transform: translateX(-8px) scale(-0.5, 0.5) translateY(-4px); }
    82.5% { transform: translateX(-10px) scale(-0.4, 0.4) translateY(0.6px); }
    85% { transform: translateX(-12px) scale(-0.3, 0.3) translateY(-4px); }
    87.5% { transform: translateX(-14px) scale(-0.2, 0.2) translateY(0.6px); }
    90% { transform: translateX(-16px) scale(-0.1, 0.1) translateY(0px); }
    92.5% { transform: translateX(-18px) scale(-0.01, 0) translateY(0px); }
    100% { transform: translateX(-18px) scale(0, 0) translateY(0px); }
}
.fx-rotate {
    animation: chatEmoteRotate 1.5s linear infinite;
}
@keyframes chatEmoteRotate {
    0% { transform: rotate(0deg); }
    100% { transform: rotate(360deg); }
}
.fx-shake {
    animation: chatEmoteShake 0.1s linear infinite;
}
@keyframes chatEmoteShake {
    0% { transform: translate(1px, 1px); }
    10% { transform: translate(-1px, -2px); }
    20% { transform: translate(-3px, 0px); }
    30% { transform: translate(3px, 2px); }
    40% { transform: translate(1px, -1px); }
    50% { transform: translate(-1px, 2px); }
    60% { transform: translate(-3px, 1px); }
    70% { transform: translate(3px, 1px); }
    80% { transform: translate(-1px, -1px); }
    90% { transform: translate(1px, 2px); }
    100% { transform: translate(1px, -2px); }
}
.fx-jam {
    animation: chatEmoteJam 0.6s linear infinite;
}
@keyframes chatEmoteJam {
    0% { transform: translate(-2px, -2px) rotate(-6deg); }
    10% { transform: translate(-1.5px, -2px) rotate(-8deg); }
    20% { transform: translate(1px, -1.5px) rotate(-8deg); }
    30% { transform: translate(3px, 2.5px) rotate(-6deg); }
    40% { transform: translate(3px, 4px) rotate(-2deg); }
    50% { transform: translate(2px, 4px) rotate(3deg); }
    60% { transform: translate(1px, 4px) rotate(3deg); }
    70% { transform: translate(-0.5px, 3px) rotate(2deg); }
    80% { transform: translate(-1.25px, 1px) rotate(0deg); }
    90% { transform: translate(-1.75px, -0.5px) rotate(-2deg); }
    100% { transform: translate(-2px, -2px) rotate(-5deg); }
}
.fx-bounce {
    transform-origin: bottom center;
    animation: chatEmoteBounce 0.5s linear infinite;
}
@keyframes chatEmoteBounce {
    0% { transform: scale(0.8, 1); }
    10% { transform: scale(0.9, 0.8); }
    20% { transform: scale(1, 0.4); }
    25% { transform: scale(1.2, 0.3); }
    25.001% { transform: scale(-1.2, 0.3); }
    30% { transform: scale(-1, 0.4); }
    40% { transform: scale(-0.9, 0.8); }
    50% { transform: scale(-0.8, 1); }
    60% { transform: scale(-0.9, 0.8); }
    70% { transform: scale(-1, 0.4); }
    75% { transform: scale(-1.2, 0.3); }
    75.001% { transform: scale(1.2, 0.3); }
    80% { transform: scale(1, 0.4); }
    90% { transform: scale(0.9, 0.8); }
    100% { transform: scale(0.8, 1); }
}
.fx-outer.fx-party {
    animation: chatEmoteParty 1.5s linear infinite;
}
@keyframes chatEmoteParty {
    0% { filter: sepia(0.5) hue-rotate(0deg) saturate(2.5); }
    100% { filter: sepia(0.5) hue-rotate(360deg) saturate(2.5); }
}
.emote-stack.zero-space {
    margin-left: -4px;
}
/* Slide scrolls the picture through its own box: two copies, moved by one. */
.fx-slide {
    display: block;
    overflow: hidden;
    height: 26px;
}
.fx-track {
    display: flex;
    width: 200%;
    animation: chatEmoteSlide 0.5s linear infinite;
}
.fx-track .chat-emote {
    flex: none;
}
@keyframes chatEmoteSlide {
    0% { transform: translateX(0%); }
    100% { transform: translateX(-50%); }
}
.hidden {
    display: none;
}
.msg-action.hidden {
    display: none;
}
.chat-cheer {
    color: #979797;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-cheer.purple {
    color: #9c3ee8;
}
.chat-cheer.green {
    color: #1db2a5;
}
.chat-cheer.blue {
    color: #0099fe;
}
.chat-cheer.red {
    color: #f43021;
}
.chat-badge-image {
    width: 16px;
    height: 16px;
    margin-right: 3px;
    vertical-align: middle;
}
/* A channel's profile picture: round, to tell it from the badges, and larger,
   since a circle of their size looks smaller. */
.chat-badge-image.round {
    width: 18px;
    height: 18px;
    border-radius: 50%;
    object-fit: cover;
}
.chat-redeemed {
    margin: 0 5px 0 4px;
    color: var(--ink-2);
}
.chat-redeemed-line {
    display: block;
    font-size: calc(13px * var(--text));
    line-height: calc(20px * var(--text));
}
.chat-redeemed-line .chat-redeemed {
    margin-left: 0;
}
.redeemed-icon {
    display: inline-block;
    width: 16px;
    height: 16px;
    vertical-align: middle;
}
.redeemed-cost {
    margin-left: 5px;
    color: var(--ink-2);
}
/* The words of a "Highlight My Message", in Twitch's purple. */
.highlighted .chat-segments {
    /* A box again, for the background around all of it. */
    display: inline;
    background-color: #755ebc;
    color: #ffffff;
    padding: 2px 4px;
    margin-left: 3px;
}
.chat-mention {
    color: var(--ink);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-link {
    color: oklch(0.76 0.13 295);
    text-decoration: underline;
    cursor: pointer;
}
.chat-link:hover {
    color: oklch(0.85 0.1 295);
}
/* The emote or badge under the pointer, larger. It never takes the pointer, or
   it would end the hover that shows it. */
.hover-anchor {
    position: absolute;
    width: 252px;
    margin-left: -126px;
    display: flex;
    justify-content: center;
    pointer-events: none;
    z-index: 5;
}
.hover-card {
    max-width: 252px;
    padding: 10px 12px 8px;
    gap: 6px;
    align-items: center;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--panel);
    box-shadow: 0 6px 20px oklch(0 0 0 / 0.5);
}
.hover-title {
    gap: 6px;
    align-items: center;
    justify-content: center;
}
.hover-logo {
    width: 14px;
    height: 14px;
    flex: none;
}
.hover-added {
    gap: 6px;
    align-items: center;
    align-self: stretch;
}
.hover-plus {
    font-size: calc(14px * var(--text));
    color: var(--ink-3);
}
.hover-added-picture {
    height: 24px;
    max-width: 72px;
    object-fit: contain;
}
.hover-picture {
    object-fit: contain;
}
.hover-name {
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
    text-align: center;
    overflow-wrap: anywhere;
}
.chat-bits {
    color: oklch(0.75 0.12 85);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    margin-left: 3px;
}
.chat-reply-quote {
    display: block;
    font-size: calc(12px * var(--text));
    line-height: calc(18px * var(--text));
    color: var(--ink-3);
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
/* The buttons stand on top of their message, so that it can still be read. They
   touch it, or the pointer would leave the message on its way to them. */
.chat-msg-actions {
    position: absolute;
    bottom: 100%;
    right: 10px;
    display: flex;
    padding: 1px;
    border: 1px solid var(--line);
    border-radius: 6px;
    background-color: var(--panel);
    opacity: 0;
    pointer-events: none;
}
/* Where the list ends above the message, they hang under it. */
.chat-msg-actions.below {
    top: 100%;
    bottom: auto;
}
.chat-msg:hover .chat-msg-actions {
    opacity: 1;
    pointer-events: auto;
}
.msg-action {
    width: 26px;
    height: 24px;
    border: 0;
    border-radius: 4px;
    padding: 0;
    background-color: transparent;
    color: var(--ink-2);
    display: inline-flex;
    align-items: center;
    justify-content: center;
}
.msg-action:hover {
    color: var(--ink);
    background-color: var(--raised);
}
.chat-highlights {
    margin: 8px 8px 0;
    background-color: var(--dark-3);
    border-radius: 6px;
    display: flex;
    flex-direction: column;
    flex: none;
}
.highlight-bar {
    display: flex;
    align-items: center;
    gap: 4px;
    min-height: 32px;
    padding: 0 4px;
}
.highlight-title {
    flex: 1;
    min-width: 0;
    padding-left: 4px;
    font-size: calc(12.5px * var(--text));
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}
.highlight-status {
    flex: none;
    font-size: calc(11px * var(--text));
    color: var(--ink-3);
    white-space: nowrap;
}
.highlight-btn {
    width: 22px;
    height: 24px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 5px;
    color: var(--ink-2);
}
.highlight-btn:hover {
    color: var(--ink);
    background-color: var(--line);
}
.chat-highlights.hidden,
.highlight-btn.hidden {
    display: none;
}
.highlight-btn .icon {
    width: 14px;
    height: 14px;
}
.highlight-body {
    padding: 2px 10px 9px;
}
.highlight-note {
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
}
.chat-pin-card,
.chat-poll,
.chat-prediction {
    display: flex;
    flex-direction: column;
    gap: 5px;
}
.pin-head,
.outcome-head,
.thread-head {
    display: flex;
    align-items: center;
    gap: 6px;
}
.card-btn {
    height: calc(24px + var(--text-room));
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink-2);
    border: 0;
    border-radius: 5px;
    background-color: transparent;
    padding: 0 7px;
    display: inline-flex;
    align-items: center;
}
.card-btn:hover {
    color: var(--ink);
    background-color: var(--line);
}
.pin-body {
    display: block;
    font-size: calc(13px * var(--text));
    line-height: calc(20px * var(--text));
}
.pin-sender {
    margin-right: 4px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.card-title {
    flex: 1 1 auto;
    min-width: 0;
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-outcome {
    position: relative;
    display: flex;
    flex-direction: column;
    border-radius: 5px;
    background-color: var(--raised);
    overflow: hidden;
}
.chat-outcome.winner .outcome-btn {
    color: var(--warn-fg);
}
.outcome-btn {
    flex: 1;
    min-width: 0;
    height: calc(30px + var(--text-room));
    padding: 0;
    border: 0;
    background-color: transparent;
    color: var(--ink);
    font-size: calc(13px * var(--text));
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    display: flex;
    align-items: center;
}
.outcome-btn.picked {
    text-decoration: underline;
}
.outcome-btn.disabled {
    opacity: 0.55;
}
.chat-outcome .outcome-head {
    position: relative;
    z-index: 1;
    min-height: 30px;
    padding: 0 9px;
    font-size: calc(13px * var(--text));
}
.outcome-stats {
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
    white-space: nowrap;
}
.raid-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
}
.poll-choice {
    border: 1px solid transparent;
    padding: 0;
    color: var(--ink);
    align-items: stretch;
}
.poll-choice.open:hover {
    border-color: var(--line);
}
.poll-choice.picked {
    border-color: oklch(0.70 0.18 295);
}
.poll-title {
    flex: 1 1 auto;
    min-width: 0;
}
.poll-choice.winner .poll-title {
    color: var(--warn-fg);
}
.poll-yours {
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: oklch(0.82 0.12 300);
    white-space: nowrap;
}
.poll-actions {
    display: flex;
    justify-content: flex-end;
}
.hype-track {
    height: 5px;
    border-radius: 3px;
    background-color: var(--raised);
    overflow: hidden;
}
.hype-fill {
    height: 100%;
    background-color: oklch(0.55 0.22 295);
    border-radius: 3px;
}
.outcome-track {
    position: absolute;
    left: 0;
    right: 0;
    top: 0;
    bottom: 0;
}
.outcome-fill {
    height: 100%;
    background-color: oklch(0.55 0.22 295 / 0.45);
}
.outcome-top {
    position: relative;
    z-index: 1;
    padding: 0 9px 5px;
    font-size: calc(11.5px * var(--text));
    color: var(--ink-3);
}
.your-bet {
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.bet-form {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
}
.app .bet-amount {
    width: calc(84px * var(--text));
    height: calc(32px + var(--text-room));
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 7px;
    color: var(--ink);
    padding: 4px 8px;
    font-size: calc(12.5px * var(--text));
}
.bet-balance {
    font-size: calc(11px * var(--text));
    color: var(--ink-3);
}
.chat-thread {
    margin: 8px 12px 0;
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 7px 9px;
    display: flex;
    flex-direction: column;
    gap: 5px;
    flex: none;
    max-height: 46%;
}
.user-card {
    margin: 8px 12px 0;
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 9px 0 0;
    display: flex;
    flex-direction: column;
    gap: 7px;
    flex: none;
    max-height: 52%;
}
.user-card .found-scroll {
    flex: 0 1 auto;
    min-height: 0;
    border-top: 1px solid var(--line);
}
.user-card-nothing {
    padding: 0 10px;
    font-size: calc(12.5px * var(--text));
    line-height: calc(18px * var(--text));
    color: var(--ink-3);
}
.user-card > :last-child:not(.found-scroll) {
    margin-bottom: 9px;
}
.user-card-head {
    padding: 0 7px 0 10px;
    display: flex;
    align-items: center;
    gap: 2px;
    flex: none;
}
.user-card-picture {
    width: 40px;
    height: 40px;
    margin-right: 8px;
    background-color: var(--line);
}
.user-card-names {
    flex: 1 1 auto;
    min-width: 0;
}
.user-card-name {
    font-size: calc(15px * var(--text));
    line-height: calc(20px * var(--text));
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
}
.user-card-login {
    font-size: calc(12px * var(--text));
    color: var(--ink-2);
}
.user-card-close .icon {
    width: 14px;
    height: 14px;
}
.user-card-facts {
    padding: 0 10px;
    display: flex;
    flex-direction: column;
    flex: none;
    font-size: calc(12.5px * var(--text));
    line-height: calc(18px * var(--text));
    color: var(--ink-2);
}
.thread-scroll {
    overflow-y: auto;
    min-height: 0;
}
.chat-reply-strip {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 12px;
    border-top: 1px solid var(--line);
    background-color: var(--raised);
    flex: none;
}
.chat-reply-label {
    font-size: calc(11.5px * var(--text));
    color: var(--ink-2);
    flex: 1;
    min-width: 0;
}
.chat-reply-clear {
    font-size: calc(11px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
    display: inline-flex;
    align-items: center;
}
.composer-notice {
    padding: 4px 12px;
    font-size: calc(11.5px * var(--text));
    color: oklch(0.72 0.13 35);
    flex: none;
}
.unread-dot {
    min-width: 16px;
    height: 16px;
    border-radius: 99px;
    background-color: oklch(0.62 0.18 25);
    color: var(--paper);
    font-size: 9.5px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 0 4px;
}

/* ============ Toasts ============ */
.zui-toast.zui-toast {
    border-radius: 0;
    background-color: var(--panel);
    border: 1px solid var(--line);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: calc(13px * var(--text));
    box-shadow: 0 6px 24px oklch(0 0 0 / 0.45);
    padding: 10px 12px;
    gap: 10px;
}
.zui-toast.zui-toast .zui-toast__close {
    display: none;
}
.zui-toast.zui-toast .zui-toast__action {
    border: 1px solid var(--line);
    background-color: var(--dark-3);
    color: var(--ink);
    border-radius: 4px;
    padding: 0 10px;
    height: calc(26px + var(--text-room));
    font-size: calc(12px * var(--text));
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.zui-toast.zui-toast .zui-toast__action:hover {
    background-color: var(--line);
}

/* ============ Resize grips (client-side decorations) ============ */
.grip {
    position: absolute;
    z-index: 100;
}
.grip--n {
    top: 0;
    left: 6px;
    right: 6px;
    height: 5px;
}
.grip--s {
    bottom: 0;
    left: 6px;
    right: 6px;
    height: 5px;
}
.grip--w {
    left: 0;
    top: 6px;
    bottom: 6px;
    width: 5px;
}
.grip--e {
    right: 0;
    top: 6px;
    bottom: 6px;
    width: 5px;
}
.grip--nw {
    top: 0;
    left: 0;
    width: 10px;
    height: 10px;
}
.grip--ne {
    top: 0;
    right: 0;
    width: 10px;
    height: 10px;
}
.grip--sw {
    bottom: 0;
    left: 0;
    width: 10px;
    height: 10px;
}
.grip--se {
    bottom: 0;
    right: 0;
    width: 10px;
    height: 10px;
}

"####
);
