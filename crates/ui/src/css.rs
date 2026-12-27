//! The window styling: the zgui-ui theme tokens and the application sheet.
//!
//! `THEME_CSS` is the token block every zgui-ui control reads; `SHEET` is the
//! hand-written CSS for the classes in `app.rs`. The palette follows the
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
    --zui-motion-ease-standard: ease;
    /* A slim bar in a permanently reserved right strip: the engine cannot do
       `scrollbar-gutter`, so the views that scroll reserve their own gutter. */
    --zui-scrollbar-width: 8px;
";

pub const SHEET: &str = css!(
    r####"
:root {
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
    --blue: oklch(0.546 0.215 262.9);
    --error-fg: oklch(0.838 0.090 29.2);
    --ok-fg: oklch(0.716 0.158 153.0);
    --warn-fg: oklch(0.796 0.134 81.4);
    font-family: UIFont, Archivo, sans-serif;
    font-variation-settings: "wght" 400, "wdth" 92;
    background-color: var(--paper);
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
    height: 44px;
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
.topbar-right {
    flex: 1 1 0;
    min-width: 0;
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
    border-radius: 8px;
    object-fit: cover;
}
.brand-name {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    letter-spacing: 0.01em;
    font-size: 15px;
    color: var(--ink);
}
.brand-divider {
    width: 1px;
    height: 20px;
    background-color: var(--line);
    flex: none;
}
.topbar-status {
    min-width: 0;
    flex: none;
    display: flex;
    align-items: center;
    justify-content: flex-start;
    gap: 7px;
    font-size: 12px;
    color: var(--ink-2);
    white-space: nowrap;
}
.topbar-status__strong {
    color: var(--ink);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.status-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background-color: var(--amber);
    flex: none;
    opacity: 0.9;
}
.status-dot.connected {
    background-color: oklch(0.689 0.187 148.9);
    box-shadow: 0 0 0 3px oklch(0.689 0.187 148.9 / 0.16);
    animation: livePulse 2.2s ease-in-out infinite;
}
.status-sep {
    width: 1px;
    height: 13px;
    background-color: var(--line);
    flex: none;
}
.seg {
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
    font-size: 13.5px;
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
    background-color: var(--ink);
    color: var(--paper);
}
.account-group {
    display: flex;
    align-items: center;
    gap: 8px;
    flex: none;
}
.account-name {
    font-size: 13px;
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
.account-avatar.signed-out,
.account-row__avatar.signed-out {
    background-color: oklch(0.447 0.019 285.6);
}
.caption-btns {
    display: flex;
    align-items: stretch;
    flex: none;
    height: 44px;
    margin-left: 2px;
}
.caption-btn {
    width: 46px;
    height: 44px;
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
@media (max-width: 900px) {
    .status-count {
        display: none;
    }
    .account-name {
        display: none;
    }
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
    font-size: 12px;
}
.error__text {
    flex-grow: 1;
    font-size: 12px;
}
.banner {
    flex: none;
    align-items: center;
    gap: 8px;
    padding: 4px 12px;
    border-radius: 0;
    background-color: oklch(0.25 0.035 155);
    color: oklch(0.84 0.09 155);
    font-size: 12px;
}
.banner__text {
    flex-grow: 1;
    font-size: 12px;
}

/* ============ Shared controls ============ */
.app .zui-input {
    height: 32px;
    padding: 4px 9px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--dark-3);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: 13px;
    line-height: 1.3;
}
.app .zui-native-select {
    height: 30px;
    padding: 4px 30px 4px 8px;
    border: 1px solid var(--line);
    border-radius: 7px;
    background-color: var(--dark-3);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: 12.5px;
    line-height: 1.3;
}
.zui-native-select__list .zui-native-select__option {
    font-size: 13px;
}
.app .zui-input:focus-visible,
.app .zui-native-select:focus-visible {
    border-color: var(--blue);
    box-shadow: 0 0 0 2px oklch(0.546 0.215 262.9 / 0.35);
}
.btn,
.btn-ghost-dark,
.btn-sync {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
    height: 32px;
    padding: 7px 13px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background-color: var(--raised);
    color: var(--ink);
    font-family: UIFont, Archivo, sans-serif;
    font-size: 13px;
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
.btn-ghost-dark {
    background-color: transparent;
    font-size: 12.5px;
}
.btn-ghost-dark:hover {
    background-color: var(--raised);
}
.btn-sync {
    flex: none;
    border: 0;
    background-color: var(--ink);
    color: var(--paper);
    padding: 7px 16px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
}
.btn-sync:hover {
    background-color: var(--ink-2);
}
.btn-sync.disabled {
    opacity: 0.45;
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
.fs-btn .icon {
    width: 16px;
    height: 16px;
}
.edge-btn .icon {
    width: 16px;
    height: 16px;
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
    flex: 0 0 352px;
    width: 352px;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
    overflow: hidden;
}
.right-tabs {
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
    font-size: 13px;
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
    font-size: 14.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.head-note {
    font-size: 12px;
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
    font-size: 12px;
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
    animation: livePulse 1.8s ease-in-out infinite;
}
.status-ball.is-recording {
    /* The streamer's chat color, as set on the row; purple is only the
       fallback for a row that never got one. */
    background-color: var(--channel-color, oklch(0.62 0.19 300));
    animation: livePulse 1.8s ease-in-out infinite;
}
.status-ball.is-error {
    background-color: var(--amber);
}
@keyframes livePulse {
    0%, 100% {
        opacity: 1;
        transform: scale(1);
    }
    50% {
        opacity: 0.55;
        transform: scale(0.72);
    }
}
.ch-name {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    font-size: 14px;
    color: var(--ink);
    white-space: nowrap;
}
.ch-login {
    color: var(--ink-3);
    font-size: 12px;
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
    font-size: 10.5px;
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
    font-size: 13px;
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
    font-size: 12px;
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
    font-size: 12.5px;
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    min-width: 86px;
    height: 32px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
}
.watch-row-btn:hover {
    background-color: var(--ink-2);
    border-color: var(--ink-2);
}
.row-status-word {
    flex: none;
    min-width: 86px;
    text-align: center;
    font-size: 12px;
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
    font-size: 13px;
}

/* ============ Right rail contents ============ */
.merged-subhead {
    display: flex;
    align-items: baseline;
    gap: 10px;
    padding: 9px 12px 7px;
    border-bottom: 1px solid var(--line-2);
    font-size: 11px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    color: var(--ink-2);
    text-transform: uppercase;
}
.merged-subhead .head-note {
    font-size: 12px;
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
    gap: 8px;
    font-size: 12px;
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
    font-size: 13px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    color: var(--ink);
}
.rec-meta {
    font-size: 12px;
    color: var(--ink-3);
    margin-top: 1px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.rec-status {
    font-size: 11px;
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
    font-size: 11px;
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
    font-size: 11.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    height: 24px;
    display: inline-flex;
    align-items: center;
}
.rec-stop-btn:hover {
    background-color: var(--line);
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
    width: 92px;
}
.adhoc-portrait {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-size: 12.5px;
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
    font-size: 13px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink);
}
.notif-body {
    font-size: 12.5px;
    color: var(--ink-2);
    line-height: 1.35;
}
.notif-time {
    font-size: 11.5px;
    color: var(--ink-3);
    flex: none;
    padding-top: 2px;
}
.notif-empty {
    padding: 9px 12px;
    font-size: 12px;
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
    font-size: 12px;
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
    font-size: 12.5px;
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
}
.chip__text {
    font-size: 12.5px;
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
    font-size: 11.5px;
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
    font-size: 13px;
}
.setting-row.last {
    border-bottom: 0;
}
.s-label {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    font-size: 13px;
    color: var(--ink);
}
.s-label__name {
    font-size: 13px;
    color: var(--ink);
}
.s-sub {
    font-size: 11.5px;
    color: var(--ink-3);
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
    height: 30px;
}
.setting-edit.last {
    border-bottom: 0;
}
.settings-subhead {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 0 2px;
    font-size: 11px;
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
    font-size: 12.5px;
}
.app .remote-field--code {
    flex: 0 1 112px;
}
.remote-status {
    font-size: 12px;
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
    font-size: 13px;
    font-variation-settings: "wght" 600, "wdth" 92;
    font-weight: 600;
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.account-row__sub {
    font-size: 11.5px;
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
    flex: 0 0 150px;
    width: 150px;
    display: flex;
    flex-direction: column;
    gap: 2px;
}
.settings-nav__item {
    border: 0;
    background-color: transparent;
    color: var(--ink-2);
    border-radius: 8px;
    height: 32px;
    padding: 0 10px;
    display: flex;
    align-items: center;
    font-size: 13px;
}
.settings-nav__item.starts-group {
    margin-top: 14px;
}
.settings-nav__item:hover {
    color: var(--ink);
    background-color: var(--panel);
}
.settings-nav__item.on {
    background-color: var(--raised);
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
    max-width: 680px;
    padding: 4px 18px 18px 4px;
    display: flex;
    flex-direction: column;
}
.settings-title {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    font-size: 16px;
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
    font-size: 10px;
    letter-spacing: 0.02em;
    padding: 1px 6px;
    text-transform: none;
}
.place-key {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 4px;
    padding: 0 10px 10px;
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
.setting-row.planned {
    color: var(--ink-3);
}
.setting-row.planned .s-label {
    color: var(--ink-3);
}
.planned__value {
    font-size: 12.5px;
    color: var(--ink-3);
}
.tag-planned {
    background-color: transparent;
    color: var(--ink-3);
    border: 1px solid var(--line);
    letter-spacing: 0.02em;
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
    gap: 18px;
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
    font-size: 13px;
}
.earning__title {
    font-size: 13px;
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
.prio-watched {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 0 14px 0 12px;
    height: 40px;
    border-bottom: 1px solid var(--line-2);
}
/* `ROW_HEIGHT` in `priorities.rs` is this height. */
.prio-row {
    position: relative;
    box-sizing: border-box;
    width: 100%;
    height: 44px;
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
    font-size: 13px;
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
    flex: 0 0 230px;
    width: 230px;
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
    max-width: 680px;
    padding: 2px 18px 14px 14px;
    display: flex;
    flex-direction: column;
}

/* ============ Watch ============ */
.watch-wrap {
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    flex-direction: column;
    background-color: var(--paper);
    overflow: hidden;
}
.watch-main {
    flex: 1;
    display: flex;
    min-height: 0;
    position: relative;
}
.video-col {
    position: relative;
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    background-color: var(--paper);
    overflow: hidden;
}
.wall-wrap {
    position: relative;
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    justify-content: center;
    align-items: flex-start;
    padding: 8px 8px 3px;
    overflow: hidden;
}
.wall-grid {
    display: flex;
    flex-direction: column;
    gap: 2px;
}
.wall-row {
    display: flex;
    gap: 2px;
    justify-content: center;
}
.wall-tile {
    position: relative;
    flex: none;
    display: flex;
    flex-direction: column;
    background-color: oklch(0 0 0);
    border-radius: 0;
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
.wall-video {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 100%;
    flex: 1;
    border-radius: 0;
    overflow: hidden;
    background-color: oklch(0 0 0);
}

/* The anchor tile while its stream plays: the decoded frame is
   composited underneath the interface by libplacebo, so this box
   paints nothing — transparent texels let the frame through (the
   inline background-image signal also goes to `none`). */
.wall-video.playing {
    background-color: transparent;
}

/* Same hole, one level up: the tile's own black background would
   otherwise show through the transparent video box. */
.wall-tile.playing {
    background-color: transparent;
}

.watch-controls {
    gap: 8px;
    align-items: center;
    padding: 6px 8px;
}

.watch-status {
    color: var(--ink-3);
    font-size: 12px;
}
.pic-initials {
    font-size: 40px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    color: var(--ink);
    opacity: 0.8;
}
.tile-underline {
    flex: none;
    height: 1px;
    width: 100%;
    display: flex;
}
.tile-bar {
    height: 1px;
}
.tile-bar--rest {
    flex: 1;
}
.fs-btn {
    position: absolute;
    top: 10px;
    right: 10px;
    z-index: 20;
    width: 36px;
    height: 36px;
    border-radius: 4px;
    border: 1px solid var(--line);
    background-color: var(--paper);
    color: var(--ink);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 0;
    transition-property: background-color, opacity;
    transition-duration: 120ms;
}
.fs-btn:hover {
    background-color: var(--raised);
}
.fs-btn .fs-compress {
    display: none;
}
.app.immersive .fs-btn .fs-compress {
    display: block;
}
.app.immersive .fs-btn .fs-expand {
    display: none;
}
.edge-btn {
    position: absolute;
    z-index: 15;
    width: 36px;
    height: 36px;
    border-radius: 4px;
    display: none;
    border: 1px solid var(--line);
    background-color: var(--paper);
    color: var(--ink);
    align-items: center;
    justify-content: center;
    padding: 0;
    opacity: 0;
    pointer-events: none;
    transition-property: opacity, background-color;
    transition-duration: 150ms;
}
.edge-btn:hover {
    background-color: var(--raised);
}
.app.immersive .edge-btn {
    display: flex;
}
.app.immersive .wall-wrap:hover .edge-btn {
    opacity: 1;
    pointer-events: auto;
}
.edge-right {
    right: 10px;
    top: 50%;
    transform: translateY(-50%);
}
.app.immersive .topbar {
    display: none;
}
.app.immersive .chat-dock {
    display: none;
}
.app.immersive.chat-open .chat-dock {
    display: flex;
}
.app.immersive .strip-hover-zone {
    display: block;
}
.strip-hover-zone {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    height: 24px;
    z-index: 12;
    display: none;
}
.app.immersive .functional-strip {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 16;
    transform: translateY(105%);
    transition-property: transform;
    transition-duration: 180ms;
    transition-timing-function: ease;
}
.app.immersive.strip-peek .functional-strip {
    transform: translateY(0);
}
.app.immersive.controls-idle .fs-btn {
    opacity: 0;
    pointer-events: none;
}
.app.immersive.controls-idle .wall-wrap .edge-btn {
    opacity: 0;
    pointer-events: none;
}

.functional-strip {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 7px 10px 8px;
    border-top: 1px solid var(--line);
    background-color: var(--panel);
}
.strip-row {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    flex-wrap: wrap;
}
.strip-label {
    flex: none;
    width: 96px;
    display: flex;
    align-items: center;
}
.strip-label__text {
    font-size: 10px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    color: var(--ink-3);
    text-transform: uppercase;
    white-space: nowrap;
}
.groups-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
    min-width: 0;
}
.groups-empty {
    font-size: 12px;
    color: var(--ink-3);
}
.group-chip-unit {
    display: inline-flex;
    align-items: stretch;
    gap: 4px;
}
.group-chip {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 4px 8px;
    color: var(--ink);
    font-size: 12px;
    max-width: 340px;
    min-width: 0;
}
.group-chip:hover {
    background-color: var(--raised);
}
.group-chip.editing {
    border-color: var(--gcolor, var(--ink-3));
    box-shadow: inset 0 0 0 1px var(--gcolor, var(--ink-3));
}
.group-bar {
    width: 14px;
    height: 10px;
    flex: none;
    border-radius: 2px;
}
.group-names {
    display: flex;
    align-items: center;
    font-size: 12px;
    white-space: nowrap;
    overflow: hidden;
}
.group-status {
    font-size: 10.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-3);
    white-space: nowrap;
    flex: none;
}
.group-status.synced {
    color: oklch(0.838 0.121 159.6);
}
.group-sync-btn {
    border: 1px solid var(--line);
    background-color: var(--raised);
    color: var(--ink);
    border-radius: 6px;
    padding: 4px 10px;
    font-size: 11.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    flex: none;
    height: 28px;
    display: inline-flex;
    align-items: center;
}
.group-sync-btn:hover {
    background-color: var(--line);
}
.group-sync-btn.disabled {
    opacity: 0.6;
}
.group-del {
    border: 1px solid var(--line);
    background-color: var(--raised);
    color: var(--ink-3);
    border-radius: 6px;
    width: 26px;
    font-size: 13px;
    line-height: 1;
    padding: 0;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
}
.group-del:hover {
    background-color: oklch(0.285 0.035 19.5);
    color: oklch(0.838 0.090 29.2);
}
.rowb-status {
    flex: none;
    width: 285px;
    min-width: 0;
    display: flex;
    align-items: center;
    overflow: hidden;
}
.rowb-status__text {
    width: 100%;
    font-size: 12px;
    color: var(--ink-3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}
.wall-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
    min-width: 0;
}
.wall-chip-unit {
    display: inline-flex;
    flex-direction: column;
    align-items: stretch;
    gap: 4px;
}
.wall-chip-top {
    display: inline-flex;
    align-items: center;
    gap: 3px;
}
.wall-mix {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 0 3px;
}
.wall-mix-label {
    font-family: UIFont, Archivo, sans-serif;
    font-size: 9px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-3);
    width: 8px;
    flex: none;
    text-align: center;
}
.wall-fader {
    width: 68px;
    flex: none;
    height: 14px;
}
.wall-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    background-color: var(--paper);
    border: 1px solid var(--line);
    border-radius: 999px;
    padding: 4px 9px;
    font-size: 12px;
    transition-property: background-color, border-color;
    transition-duration: 150ms;
}
.wall-chip:hover {
    border-color: oklch(0.438 0.030 265.3);
}
.wall-chip.selected {
    background-color: var(--raised);
    border-color: var(--ink);
    box-shadow: inset 0 0 0 1px var(--ink);
}
.wall-swatch {
    width: 10px;
    height: 10px;
    border-radius: 2px;
    flex: none;
}
.wall-chip-name {
    font-family: BrandFont, Chillax, sans-serif;
    font-variation-settings: "wght" 700;
    font-weight: 700;
    white-space: nowrap;
    font-size: 12px;
}
.wall-chip-check {
    width: 13px;
    flex: none;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    color: oklch(0.838 0.121 159.6);
    text-align: center;
    font-size: 11px;
}
.wall-chip-gdot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex: none;
}
.wall-mute {
    width: 22px;
    height: 22px;
    border: 1px solid var(--line);
    background-color: var(--dark-3);
    border-radius: 4px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--ink);
    padding: 0;
    flex: none;
    margin-left: 3px;
}
.wall-mute.is-muted {
    color: var(--ink-3);
}
.wall-solo {
    width: 22px;
    height: 22px;
    border: 1px solid var(--line);
    background-color: var(--dark-3);
    border-radius: 4px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--ink-3);
    padding: 0;
    flex: none;
    margin-left: 3px;
    font-family: UIFont, Archivo, sans-serif;
    font-size: 11px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    line-height: 1;
}
.wall-solo.is-solo {
    background-color: oklch(0.80 0.13 85);
    border-color: oklch(0.80 0.13 85);
    color: oklch(0.20 0.01 285);
}
.wall-chip-remove {
    width: 20px;
    height: 20px;
    border: 1px solid var(--line);
    background-color: var(--raised);
    color: var(--ink-3);
    border-radius: 4px;
    font-size: 12px;
    line-height: 1;
    padding: 0;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
}
.wall-chip-remove:hover {
    background-color: oklch(0.285 0.035 19.5);
    color: oklch(0.838 0.090 29.2);
}
.sync-progress {
    height: 3px;
    background-color: var(--raised);
    border-radius: 0;
    overflow: hidden;
    position: relative;
}
.sync-progress__i {
    position: absolute;
    left: 0;
    top: 0;
    bottom: 0;
    width: 38%;
    background-color: oklch(0.837 0.164 84.4);
    animation: progSlide 900ms ease-in-out infinite;
}
@keyframes progSlide {
    from {
        transform: translateX(-110%);
    }
    to {
        transform: translateX(270%);
    }
}
.candidate-strip {
    flex: none;
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding-top: 6px;
    border-top: 1px solid var(--line);
    min-width: 0;
}
.cand-label {
    flex: none;
    width: 80px;
    padding-top: 26px;
    font-size: 10px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    color: var(--ink-3);
    text-transform: uppercase;
    line-height: 1.5;
}
.cand-label.full {
    color: oklch(0.837 0.164 84.4);
    width: 118px;
}
.cand-scroll {
    flex: 1 1 auto;
    min-width: 0;
    height: 118px;
    display: flex;
    gap: 10px;
    overflow-x: scroll;
    overflow-y: hidden;
    --zgui-scrollbar-thumb: oklch(0.356 0.015 285.6);
}
.cand {
    position: relative;
    flex: none;
    width: 128px;
    display: flex;
    flex-direction: column;
}
.cand-video {
    display: flex;
    width: 128px;
    height: 72px;
    border-radius: 0;
    overflow: hidden;
    position: relative;
    padding: 0;
    border: 0;
    align-items: center;
    justify-content: center;
    transition-property: transform, filter;
    transition-duration: 150ms;
}
.cand-video:hover {
    transform: translateY(-1px);
    filter: brightness(1.12);
}
.cand-video .pic-initials {
    font-size: 22px;
}
.cand-underline {
    height: 1px;
    width: 128px;
}
.cand-name-line {
    display: flex;
    align-items: baseline;
    gap: 4px;
    padding-top: 4px;
    min-width: 0;
}
.cand-name {
    font-size: 11.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
}
.cand-meta {
    font-size: 11.5px;
    color: var(--ink-3);
    font-weight: 400;
    white-space: nowrap;
    flex: none;
}
.cand-add {
    display: flex;
    width: 128px;
    height: 22px;
    margin-top: 3px;
    border: 1px solid var(--line);
    border-radius: 0;
    background-color: var(--raised);
    color: var(--ink);
    font-size: 11.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    padding: 0;
    align-items: center;
    justify-content: center;
    line-height: 1;
}
.cand-add:hover {
    background-color: var(--line);
}
.cand-add.disabled {
    opacity: 0.45;
}

/* Chat dock */
.chat-dock {
    flex: 0 0 320px;
    width: 320px;
    border-left: 1px solid var(--line);
    background-color: var(--panel);
    border-radius: 10px;
    display: flex;
    flex-direction: column;
    min-height: 0;
    overflow: hidden;
}
.chat-head {
    padding: 9px 12px 8px;
    border-bottom: 1px solid var(--line);
    flex: none;
    display: flex;
    flex-direction: column;
}
.chat-title {
    font-size: 12px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.09em;
    text-transform: uppercase;
    color: var(--ink-3);
    display: block;
    margin-bottom: 9px;
}
.chat-pills {
    display: flex;
    flex-wrap: wrap;
    gap: 7px;
}
.chat-pill {
    border: 1.5px solid var(--line);
    background-color: var(--dark-3);
    color: var(--ink-3);
    border-radius: 999px;
    padding: 5px 12px;
    font-size: 12.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    display: inline-flex;
    gap: 6px;
    align-items: center;
}
.chat-pill:hover {
    color: var(--ink);
}
.chat-pill.active {
    color: var(--ink);
    background-color: var(--raised);
}
.pill-num {
    min-width: 17px;
    height: 17px;
    border-radius: 99px;
    background-color: var(--line);
    color: var(--ink);
    font-size: 10.5px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 0 4px;
}
.points-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 8px 12px 0;
    padding: 9px 11px;
    background-color: var(--raised);
    border: 1px solid var(--line);
    border-radius: 6px;
    font-size: 12.5px;
    flex: none;
    min-height: 35px;
}
.pb-guest {
    color: var(--ink-3);
    font-size: 12.5px;
}
.pb-icon {
    width: 18px;
    height: 18px;
    align-self: center;
}
.pb-balance {
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.pb-streak {
    color: var(--ink-2);
}
.pb-earning {
    color: var(--ink-3);
}
.chat-messages {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
}
.chat-empty {
    padding: 18px 8px;
    font-size: 12.5px;
    color: var(--ink-3);
    text-align: center;
}
.chat-input-row {
    display: flex;
    gap: 8px;
    padding: 9px 12px;
    border-top: 1px solid var(--line);
    flex: none;
    align-items: center;
}
.app .chat-input {
    flex: 1;
    min-width: 0;
    width: auto;
    height: 40px;
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 9px;
    color: var(--ink);
    padding: 8px 12px;
    font-size: 13.5px;
}
.chat-send {
    border: 0;
    background-color: var(--ink);
    color: var(--paper);
    border-radius: 9px;
    padding: 9px 16px;
    font-family: UIFont, Archivo, sans-serif;
    font-size: 13px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    height: 40px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex: none;
}
.chat-send.disabled {
    opacity: 0.45;
}
.chat-body {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
}
.chat-msg-list {
    display: flex;
    flex-direction: column;
    gap: 3px;
}
.chat-msg {
    display: flex;
    flex-direction: column;
    border-radius: 4px;
    padding: 1px 2px;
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
    border-left-color: #3fa9f5;
    background-color: oklch(0.5 0.1 240 / 0.22);
}
.chat-msg.hl-first {
    border-left-color: #2fd19a;
    background-color: oklch(0.55 0.11 165 / 0.2);
}
.chat-notice {
    display: block;
    font-size: 11.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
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
.chat-msg.action .chat-sender {
    font-style: italic;
}
/* One inline flow: the name, badges, words and emotes wrap as a paragraph. */
.chat-msg-line {
    display: block;
    font-size: 12.5px;
    line-height: 1.35;
}
.chat-time {
    color: var(--ink-3);
    font-size: 10.5px;
    margin-right: 4px;
}
.chat-badge {
    font-size: 8.5px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.03em;
    color: var(--paper);
    background-color: var(--ink-3);
    border-radius: 3px;
    padding: 1px 4px;
    margin-right: 4px;
}
.chat-sender {
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-source {
    margin-left: 4px;
    color: var(--ink-3);
    font-size: 11px;
}
.chat-colon {
    color: var(--ink-3);
    margin-right: 4px;
}
.chat-segments {
    display: inline;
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
    font-size: 10px;
    white-space: nowrap;
    color: var(--ink-3);
}
/* A zero-width emote overlays its base emote, centered: the stack box is
   the base emote's size, the overlay keeps its own aspect at that height
   and bleeds past the base's sides when it is wider (WideAlert-style). */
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
.chat-redeemed {
    margin-left: 4px;
    color: var(--ink-2);
}
.chat-mention {
    color: var(--ink);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.chat-link {
    color: var(--accent, var(--ink));
    text-decoration: underline;
}
.chat-bits {
    color: oklch(0.75 0.12 85);
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    margin-left: 3px;
}
.chat-reply-quote {
    color: var(--ink-3);
    font-size: 11px;
    border-left: 2px solid var(--line);
    padding-left: 6px;
    margin-bottom: 1px;
}
.chat-msg-actions {
    display: flex;
    gap: 4px;
    margin-left: 2px;
}
.msg-action {
    font-size: 10.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-3);
    border-radius: 4px;
    padding: 1px 5px;
    display: inline-flex;
    align-items: center;
}
.msg-action:hover {
    color: var(--ink);
    background-color: var(--raised);
}
.chat-pin-card,
.chat-card {
    margin: 8px 12px 0;
    padding: 8px 10px;
    background-color: var(--raised);
    border: 1px solid var(--line);
    border-radius: 6px;
    display: flex;
    flex-direction: column;
    gap: 3px;
    flex: none;
}
.pin-head,
.card-head,
.outcome-head,
.thread-head {
    display: flex;
    align-items: center;
    gap: 6px;
}
.pin-label {
    font-size: 10px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: var(--ink-3);
}
.pin-by {
    font-size: 11px;
    color: var(--ink-2);
}
.card-btn {
    font-size: 11px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
    border: 1px solid var(--line);
    border-radius: 5px;
    padding: 2px 7px;
    display: inline-flex;
    align-items: center;
}
.card-btn:hover {
    color: var(--ink);
    background-color: var(--dark-3);
}
.pin-body {
    display: block;
    font-size: 12.5px;
}
.pin-sender {
    margin-right: 4px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
}
.pin-expiry {
    font-size: 10.5px;
    color: var(--ink-3);
}
.chat-card {
    gap: 5px;
}
.card-title {
    font-size: 12.5px;
    font-variation-settings: "wght" 800, "wdth" 92;
    font-weight: 800;
}
.card-status {
    font-size: 11px;
    color: var(--ink-3);
}
.chat-outcome {
    display: flex;
    flex-direction: column;
    gap: 2px;
}
.chat-outcome.winner .outcome-btn {
    outline: 1px solid oklch(0.75 0.12 85);
}
.outcome-btn {
    font-size: 12.5px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    border-radius: 5px;
    padding: 2px 8px;
    background-color: var(--dark-3);
    display: inline-flex;
    align-items: center;
}
.outcome-btn.picked {
    outline: 1px solid var(--ink-2);
}
.outcome-btn.disabled {
    opacity: 0.55;
}
.outcome-stats {
    font-size: 11px;
    color: var(--ink-2);
}
.outcome-track {
    height: 5px;
    border-radius: 3px;
    background-color: var(--dark-3);
    overflow: hidden;
}
.outcome-fill {
    height: 100%;
    background-color: var(--ink-2);
    border-radius: 3px;
}
.outcome-top {
    font-size: 11px;
    color: var(--ink-3);
}
.your-bet {
    font-size: 12px;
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
    width: 84px;
    height: 32px;
    background-color: var(--dark-3);
    border: 1px solid var(--line);
    border-radius: 7px;
    color: var(--ink);
    padding: 4px 8px;
    font-size: 12.5px;
}
.bet-balance {
    font-size: 11px;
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
    font-size: 11.5px;
    color: var(--ink-2);
    flex: 1;
    min-width: 0;
}
.chat-reply-clear {
    font-size: 11px;
    font-variation-settings: "wght" 700, "wdth" 92;
    font-weight: 700;
    color: var(--ink-2);
    display: inline-flex;
    align-items: center;
}
.composer-notice {
    padding: 4px 12px;
    font-size: 11.5px;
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
    height: 26px;
    font-size: 12px;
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

@media (max-width: 1020px) {
    .rowb-status {
        width: 230px;
        flex: 0 1 230px;
    }
}
"####
);
