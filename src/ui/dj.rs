//! Spotify's DJ: the orb in the player bar and the panel that grows out of it.
//!
//! The look, the mark and the timings follow Rustify
//! (github.com/Davidonchik/rustify, MIT), redrawn with egui in the theme's colours.

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, CornerRadius, Frame, Galley, Key, Layout, Mesh, Painter, Pos2, Rect,
    Response, Role, Sense, Shape, Stroke, StrokeKind, UiBuilder, Vec2, WidgetInfo, lerp, pos2,
    vec2,
};
use librespot_playback::narration::VOICE;

use crate::app::App;
use crate::dj::{Failure, MAX_PROMPT_CHARS, Message, Thought};
use crate::i18n::{Locale, gettext};
use crate::made_for_you::DJ_URI;
use crate::model::Action;
use crate::motion;
use crate::theme::{self, Icon, Palette};

use super::widgets;

/// Shown until Spotify's own suggestions arrive, and when it has none.
const IDEAS: [&str; 5] = [
    "Calm music for late-night coding",
    "Something upbeat I haven't heard before",
    "Rock from the 2000s",
    "Play my old favorites",
    "Change the vibe",
];

/// The panel's and the mark's colours, mixed from the theme in use.
#[derive(Clone, Copy)]
struct Colors {
    /// The menus' fill, opaque: what everything else is mixed on.
    base: Color32,
    /// How see-through the theme's menus are, 1 being solid.
    solid: f32,
    text: Color32,
    /// Words beside the main ones.
    soft: Color32,
    accent: Color32,
    on_accent: Color32,
    /// The accent, nearer to the text: strokes that have to stand out.
    glow: Color32,
}

impl Colors {
    fn new(palette: &Palette) -> Self {
        Self {
            base: palette.overlay.to_opaque(),
            // A large panel full of text: what is behind must not read through.
            solid: (f32::from(palette.overlay.a()) / 255.0).max(0.97),
            text: palette.text,
            soft: palette.text.lerp_to_gamma(palette.secondary, 0.4),
            accent: palette.accent,
            on_accent: palette.on_accent,
            glow: palette.accent.lerp_to_gamma(palette.text, 0.3),
        }
    }

    /// The menus' fill with some of the accent in it.
    fn tinted(&self, accent: f32) -> Color32 {
        self.base.lerp_to_gamma(self.accent, accent)
    }

    /// A thin layer of the text's colour.
    fn wash(&self, alpha: f32) -> Color32 {
        self.text.gamma_multiply(alpha)
    }
}

const BUTTON_RECT_ID: &str = "dj-button-rect";
/// The orb, as large as the icon buttons beside it.
const ORB: f32 = 30.0;
const PANEL: Vec2 = vec2(452.0, 404.0);
const MIN_HEIGHT: f32 = 300.0;
const MARGIN: f32 = 14.0;
const GAP: f32 = 12.0;
const RADIUS: f32 = 30.0;
const OPEN_SECONDS: f32 = 0.32;
/// How long a sent request takes from the field to its place.
const SEND_SECONDS: f32 = 0.48;
const REPLY_SECONDS: f32 = 0.38;

/// Whether DJ is what plays.
fn playing(app: &App) -> bool {
    app.playing_context_uri().as_deref() == Some(DJ_URI)
}

/// The orb that opens the panel. It moves with DJ's voice.
pub fn button(app: &mut App, ui: &mut egui::Ui) {
    let colors = Colors::new(&app.palette);
    let label = gettext(app.locale, "Spotify DJ");
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(ORB), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), &label));
    ui.ctx()
        .data_mut(|data| data.insert_temp(egui::Id::unique(BUTTON_RECT_ID), rect));
    let level = voice_level(app, ui.ctx());
    let lit = ui.ctx().animate_bool_with_time(
        egui::Id::unique("dj-orb-lit"),
        app.dj.open || response.hovered() || playing(app),
        motion::seconds(ui.ctx(), 0.2),
    );
    let mut painter = ui.painter().clone();
    painter.multiply_opacity(0.7 + 0.3 * lit);
    let size = ORB - 4.0 + 2.0 * lit;
    logo(
        &painter,
        colors,
        rect.center(),
        size,
        clock(ui.ctx()),
        level,
    );
    theme::focus_ring(ui, &response);
    if response.on_hover_text(label).clicked() {
        app.actions.push(Action::ToggleDjPanel);
    }
}

/// The panel above the orb, while it is open or on its way.
pub fn panel(app: &mut App, ctx: &egui::Context) {
    if let Some(line) = VOICE.line() {
        app.dj.hear(&line);
        if ctx.input(|input| input.focused) {
            theme::repaint_after(ctx, Duration::from_millis(33));
        }
    }
    app.dj.expire();
    let t = ctx.animate_bool_with_time(
        egui::Id::unique("dj-panel-open"),
        app.dj.open,
        motion::seconds(ctx, OPEN_SECONDS),
    );
    if t <= 0.0 {
        return;
    }
    let screen = ctx.content_rect();
    let home = ctx
        .data(|data| data.get_temp::<Rect>(egui::Id::unique(BUTTON_RECT_ID)))
        .unwrap_or_else(|| {
            Rect::from_center_size(
                pos2(screen.right() - 60.0, screen.bottom() - 44.0),
                Vec2::splat(ORB),
            )
        });
    let target = panel_rect(home, screen);
    let (body, radius) = grown(home, target, t);
    let area = egui::Area::new(egui::Id::unique("dj-panel"))
        .order(egui::Order::Foreground)
        .fixed_pos(target.min)
        .constrain(false)
        .fade_in(false)
        .interactable(app.dj.open)
        .show(ctx, |ui| {
            // On its way the panel is still partly over the player bar.
            ui.set_clip_rect(screen);
            ui.allocate_rect(target, Sense::hover());
            let mut painter = ui.painter().clone();
            painter.multiply_opacity(smoothstep(0.0, 0.24, t));
            painter.add(
                egui::epaint::Shadow {
                    offset: [0, 8],
                    blur: 28,
                    spread: 0,
                    color: Color32::from_black_alpha(110),
                }
                .as_shape(body, CornerRadius::same(radius as u8)),
            );
            let colors = Colors::new(&app.palette);
            gradient(
                &painter,
                body,
                radius,
                colors.tinted(0.20).gamma_multiply(colors.solid),
                colors.tinted(0.08).gamma_multiply(colors.solid),
            );
            // Against a page as dark as the panel, its edge has to show.
            painter.rect_stroke(
                body,
                CornerRadius::same(radius as u8),
                Stroke::new(1.0, colors.wash(0.12)),
                StrokeKind::Inside,
            );
            if t <= 0.36 {
                return;
            }
            ui.multiply_opacity(smoothstep(0.36, 0.88, t));
            ui.set_clip_rect(body.shrink(4.0).intersect(target));
            if !app.dj.open {
                ui.disable();
            }
            contents(app, ui, target);
        });
    // The mark drifts and the request's clock ticks while the panel is seen.
    if ctx.input(|input| input.focused) {
        let busy = app.dj.thinking();
        theme::repaint_after(ctx, Duration::from_millis(if busy { 16 } else { 33 }));
    }
    let panel = area.response.rect;
    if app.dj.open
        && ctx.input(|input| {
            input.pointer.any_pressed()
                && input
                    .pointer
                    .interact_pos()
                    .is_some_and(|pos| !panel.contains(pos) && !home.contains(pos))
        })
    {
        app.dj.open = false;
    }
}

fn panel_rect(home: Rect, screen: Rect) -> Rect {
    let width = PANEL.x.min((screen.width() - 2.0 * MARGIN).max(1.0));
    let bottom = home.top() - GAP;
    let height = (bottom - screen.top() - MARGIN).clamp(MIN_HEIGHT, PANEL.y);
    let left = (home.center().x - width / 2.0).clamp(
        screen.left() + MARGIN,
        (screen.right() - width - MARGIN).max(screen.left() + MARGIN),
    );
    Rect::from_min_size(pos2(left, bottom - height), vec2(width, height))
}

/// The panel's outline and corner radius on its way from the orb: the top
/// reaches out first and the bottom lets go of the orb last.
fn grown(home: Rect, target: Rect, t: f32) -> (Rect, f32) {
    let spread = smoothstep(0.10, 0.96, t);
    let mut body = home.lerp_towards(&target, spread);
    body.min.y = lerp(home.top()..=target.top(), smoothstep(0.0, 0.94, t));
    body.max.y = lerp(home.bottom()..=target.bottom(), smoothstep(0.28, 1.0, t));
    let radius = lerp(ORB / 2.0..=RADIUS, spread);
    (body, radius.min(body.width().min(body.height()) / 2.0))
}

fn contents(app: &mut App, ui: &mut egui::Ui, area: Rect) {
    let (w, h) = (area.width(), area.height());
    let at = |x: f32, y: f32, w: f32, h: f32| {
        Rect::from_min_size(area.min + vec2(x, y), vec2(w.max(1.0), h.max(1.0)))
    };
    let actions_height = if h < 340.0 { 42.0 } else { 70.0 };
    header(app, ui, at(18.0, 13.0, w - 36.0, 36.0));
    let field = at(12.0, h - 66.0, w - 24.0, 54.0);
    let send = Rect::from_center_size(
        pos2(field.right() - 27.0, field.center().y),
        Vec2::splat(40.0),
    );
    actions(
        app,
        ui,
        at(18.0, h - 81.0 - actions_height, w - 36.0, actions_height),
    );
    input(app, ui, field, send);
    // Last, as a request on its way passes over the field and the buttons.
    conversation(
        app,
        ui,
        at(20.0, 58.0, w - 40.0, h - 151.0 - actions_height),
        send.center(),
    );
}

fn header(app: &mut App, ui: &mut egui::Ui, area: Rect) {
    let colors = Colors::new(&app.palette);
    let locale = app.locale;
    let level = voice_level(app, ui.ctx());
    let mark = pos2(area.left() + 18.0, area.center().y);
    logo(ui.painter(), colors, mark, 31.0, clock(ui.ctx()), level);
    let title = ui.painter().text(
        pos2(area.left() + 44.0, area.center().y),
        Align2::LEFT_CENTER,
        "DJ X",
        theme::bold(17.0),
        colors.text,
    );

    let close = Rect::from_center_size(
        pos2(area.right() - 18.0, area.center().y),
        Vec2::splat(36.0),
    );
    if icon(
        ui,
        colors,
        "dj-close",
        close,
        Icon::ChevronDown,
        &gettext(locale, "Collapse DJ"),
    ) {
        app.dj.open = false;
    }

    // The words and the switch act as one.
    let label = gettext(locale, "Auto-skip voice");
    let track =
        Rect::from_center_size(pos2(close.left() - 28.0, area.center().y), vec2(42.0, 24.0));
    let room = (track.left() - 10.0 - title.right() - 12.0).max(1.0);
    let galley = fit(
        ui.painter(),
        &label,
        &[15.0, 14.0, 13.0],
        room,
        34.0,
        colors.text,
    );
    let words =
        Align2::RIGHT_CENTER.anchor_size(pos2(track.left() - 10.0, area.center().y), galley.size());
    let response = ui.interact(
        words.union(track),
        egui::Id::unique("dj-mute"),
        Sense::click(),
    );
    let muted = app.settings.dj_skip_speech;
    response.widget_info(|| WidgetInfo::selected(Role::Switch, true, muted, &label));
    ui.painter().galley(words.min, galley, colors.text);
    let on = ui.ctx().animate_bool_with_time(
        egui::Id::unique("dj-mute-on"),
        muted,
        motion::seconds(ui.ctx(), 0.15),
    );
    ui.painter().rect_filled(
        track,
        CornerRadius::same(12),
        colors.wash(0.22).lerp_to_gamma(colors.accent, on),
    );
    let knob = lerp(track.left() + 12.0..=track.right() - 12.0, on);
    ui.painter().circle_filled(
        pos2(knob, track.center().y),
        9.5,
        colors.text.lerp_to_gamma(colors.on_accent, on),
    );
    theme::focus_ring(ui, &response);
    if response.clicked() {
        app.actions.push(Action::MuteDj(!muted));
    }
}

fn conversation(app: &mut App, ui: &mut egui::Ui, area: Rect, origin: Pos2) {
    let colors = Colors::new(&app.palette);
    let locale = app.locale;
    let reduced = motion::reduced(ui.ctx());
    let progress = |at: Option<Instant>, seconds: f32| match at {
        Some(at) if !reduced => (at.elapsed().as_secs_f32() / seconds).min(1.0),
        _ => 1.0,
    };
    let sent = progress(app.dj.asked_at, SEND_SECONDS);
    let said = progress(app.dj.said_at, REPLY_SECONDS);
    if sent < 1.0 || said < 1.0 {
        ui.ctx().request_repaint();
    }
    let prompt = app.dj.prompt().map(|message| match message {
        Message::Asked(text) => text.clone(),
        _ => gettext(locale, "Let DJ pick").into_owned(),
    });
    let mut body = area;
    if prompt.is_some() {
        body.min.y = (area.top() + 42.0).min(area.bottom());
    }
    let clip = ui.clip_rect().intersect(area);
    if let Some(thought) = &mut app.dj.thought {
        body = thinking(
            ui,
            colors,
            thought,
            locale,
            body,
            smoothstep(0.38, 0.98, sent),
        );
    }
    let reply = match app.dj.reply() {
        Some(message) => Some(words(message, locale)),
        None if app.dj.messages.is_empty() => {
            Some(gettext(locale, "DJ X here. What can I play for you?").into_owned())
        }
        None => None,
    };
    if let Some(reply) = reply {
        let shown = smoothstep(0.1, 0.94, said);
        let mut painter = ui.painter().with_clip_rect(clip);
        painter.multiply_opacity(shown);
        let sizes = [27.0, 25.0, 23.0, 21.0, 19.0, 18.0, 17.0, 16.0];
        let size = vec2(body.width() - 22.0, body.height());
        let galley = fit(&painter, &reply, &sizes, size.x, size.y, colors.text);
        let top = body.center().y - galley.size().y / 2.0 + 7.0 * (1.0 - shown);
        painter.galley(pos2(body.left() + 3.0, top), galley, colors.text);
        ui.interact(body, egui::Id::unique("dj-reply"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, &reply));
    }
    if let Some(prompt) = prompt {
        let slot = Rect::from_min_size(area.min + vec2(0.0, 1.0), vec2(area.width(), 36.0));
        bubble(ui.painter(), colors, slot, &prompt, origin, sent);
    }
}

/// What DJ said, or why it didn't.
fn words(message: &Message, locale: Locale) -> String {
    match message {
        Message::Asked(text) | Message::Said(text) => return text.clone(),
        Message::Picked => gettext(locale, "Let DJ pick"),
        Message::Playing => gettext(locale, "Your set is ready."),
        Message::Superseded => gettext(locale, "You picked something else, so DJ left it playing."),
        Message::Failed(failure) => match failure {
            Failure::NotConnected => gettext(
                locale,
                "DJ needs playback on this computer, and it isn't connected.",
            ),
            Failure::NoAccess => gettext(
                locale,
                "DJ needs access to Spotify. Authorize it in Settings → Spotify Soloist.",
            ),
            Failure::Unavailable => {
                gettext(locale, "Spotify doesn't offer DJ requests to this account.")
            }
            Failure::NothingFound => gettext(locale, "DJ found nothing for that. Try other words."),
            Failure::TimedOut => gettext(locale, "DJ took too long to answer. Try again."),
            Failure::Other => gettext(locale, "DJ couldn't take the request. Try again."),
        },
    }
    .into_owned()
}

/// The request, which leaves the send button and unfurls in its place: its
/// top goes first and its bottom catches up.
fn bubble(painter: &Painter, colors: Colors, slot: Rect, text: &str, origin: Pos2, t: f32) {
    let lead = smoothstep(0.0, 0.69, t);
    let tail = smoothstep(0.13, 0.79, t);
    let open = smoothstep(0.45, 0.95, t);
    let room = (slot.width() - 42.0).max(44.0) - 30.0;
    let ellipsis = Some(crate::bidi::ELLIPSIS);
    let galley = crate::bidi::layout(
        painter,
        text,
        theme::medium(15.0),
        colors.text,
        room,
        1,
        ellipsis,
    );
    let width = lerp(
        40.0 - 16.0 * (lead - tail)..=(galley.size().x + 30.0).max(44.0),
        open,
    );
    let right = lerp(origin.x + 20.0..=slot.right(), lead);
    let rect = Rect::from_min_max(
        pos2(right - width, lerp(origin.y - 20.0..=slot.top(), lead)),
        pos2(right, lerp(origin.y + 20.0..=slot.bottom(), tail)),
    );
    let radius = rect.width().min(rect.height()) / 2.0;
    gradient(
        painter,
        rect,
        radius,
        colors.accent.lerp_to_gamma(colors.tinted(0.42), open),
        colors.accent.lerp_to_gamma(colors.tinted(0.32), lead),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(radius as u8),
        Stroke::new(1.0, colors.soft.gamma_multiply(0.26 * open)),
        StrokeKind::Inside,
    );
    let mut inside = painter.with_clip_rect(rect.shrink(5.0));
    inside.multiply_opacity(smoothstep(0.60, 0.94, t));
    let left = rect.right() - 15.0 - galley.size().x;
    inside.galley(
        pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        colors.text,
    );
}

/// The steps of a request, first done first.
fn steps(thought: &Thought, locale: Locale) -> Vec<String> {
    let sent = thought
        .request
        .then(|| gettext(locale, "Request sent").into_owned());
    let music = (!thought.failed).then(|| {
        if thought.working() {
            gettext(locale, "DJ is choosing music").into_owned()
        } else {
            gettext(locale, "Music selected").into_owned()
        }
    });
    [sent, music].into_iter().flatten().collect()
}

fn seconds(elapsed: Duration, locale: Locale) -> String {
    let tenths = (elapsed.as_secs_f64() * 10.0).round().max(1.0) as u64;
    // Translators: {seconds} is how long DJ thought, such as 3.2.
    gettext(locale, "{seconds}s").replace("{seconds}", &format!("{}.{}", tenths / 10, tenths % 10))
}

/// How DJ gets on with the request. Returns the room left for its answer.
fn thinking(
    ui: &mut egui::Ui,
    colors: Colors,
    thought: &mut Thought,
    locale: Locale,
    area: Rect,
    enter: f32,
) -> Rect {
    let working = thought.working();
    if area.height() < if working { 26.0 } else { 54.0 } {
        return area;
    }
    let ctx = ui.ctx().clone();
    let settle = ctx.animate_bool_with_time(
        egui::Id::unique("dj-thought-settled"),
        !working,
        motion::seconds(&ctx, 0.35),
    );
    let fold = ctx.animate_bool_with_time(
        egui::Id::unique("dj-thought-open"),
        thought.open,
        motion::seconds(&ctx, 0.28),
    );
    let time = if motion::reduced(&ctx) {
        0.0
    } else {
        thought.elapsed().as_secs_f32()
    };
    let mut painter = ui.painter().clone();
    painter.multiply_opacity(enter);

    let head = Rect::from_min_size(
        area.min + vec2(2.0, 4.0 * (1.0 - enter)),
        vec2(area.width() - 4.0, 32.0),
    );
    let y = head.center().y;
    orbit(
        &painter,
        colors,
        pos2(head.left() + 12.0, y),
        lerp(24.0..=20.0, settle),
        time,
    );
    let (label, size) = if working {
        (gettext(locale, "Thinking…"), 17.0)
    } else {
        (gettext(locale, "Thought for"), 15.0)
    };
    let title = painter.text(
        pos2(head.left() + 32.0, y),
        Align2::LEFT_CENTER,
        &label,
        theme::semibold(size),
        if working { colors.text } else { colors.soft },
    );
    let elapsed = seconds(thought.elapsed(), locale);
    let timer = painter.layout_no_wrap(elapsed.clone(), egui::FontId::monospace(12.5), colors.soft);
    let badge = Rect::from_min_size(
        pos2(title.right() + 8.0, y - 10.0),
        vec2(timer.size().x + 12.0, 20.0),
    );
    painter.rect_filled(
        badge,
        CornerRadius::same(6),
        colors.wash(lerp(0.10..=0.06, settle)),
    );
    painter.galley(badge.center() - timer.size() / 2.0, timer, colors.soft);

    let steps = steps(thought, locale);
    let room = area.height() - 32.0 - if working { 0.0 } else { 24.0 };
    let count = steps.len().min((room / 21.0).max(0.0) as usize);
    if count > 0 {
        let hit = Rect::from_min_max(head.min, pos2(badge.right() + 24.0, head.bottom()));
        let response = ui.interact(hit, egui::Id::unique("dj-thought"), Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::Button,
                true,
                thought.open,
                format!("{label} {elapsed}"),
            )
        });
        theme::focus_ring(ui, &response);
        if response.clicked() {
            thought.open = !thought.open;
        }
        let ink = colors
            .soft
            .gamma_multiply(if response.hovered() { 1.0 } else { 0.72 });
        let bend = 2.0 * (1.0 - 2.0 * fold);
        let tip = pos2(badge.right() + 13.0, y);
        painter.line(
            vec![
                tip + vec2(-4.0, -bend),
                tip + vec2(0.0, bend),
                tip + vec2(4.0, -bend),
            ],
            Stroke::new(1.6, ink),
        );
    }

    let spacing = (room / count.max(1) as f32).clamp(21.0, 26.0);
    let skipped = steps.len() - count;
    for (index, step) in steps.iter().skip(skipped).enumerate() {
        let shown = smoothstep((0.5 + index as f32 * 0.18).min(0.9), 1.0, fold);
        if shown <= 0.0 {
            continue;
        }
        let mut painter = painter.clone();
        painter.multiply_opacity(shown);
        let mark = pos2(
            head.left() + 12.0,
            head.bottom() + spacing * (index as f32 + 0.5) - 4.0 * (1.0 - shown),
        );
        if index > 0 {
            painter.line_segment(
                [mark - vec2(0.0, spacing - 8.0), mark - vec2(0.0, 8.0)],
                Stroke::new(1.0, colors.soft.gamma_multiply(0.32)),
            );
        }
        let active = working && index + 1 == count;
        if active {
            let pulse = 0.5 + 0.5 * (time * 3.9).cos();
            painter.circle_filled(mark, 5.5 + pulse, colors.soft.gamma_multiply(0.14));
            painter.circle_filled(mark, 2.75, colors.text.gamma_multiply(0.7 + 0.3 * pulse));
        } else {
            painter.line(
                vec![
                    mark + vec2(-4.5, -0.5),
                    mark + vec2(-1.0, 3.0),
                    mark + vec2(5.0, -3.0),
                ],
                Stroke::new(1.7, colors.glow),
            );
        }
        painter.text(
            pos2(head.left() + 32.0, mark.y),
            Align2::LEFT_CENTER,
            step,
            theme::medium(14.0),
            if active {
                colors.text
            } else {
                colors.soft.gamma_multiply(0.85)
            },
        );
    }
    let trace = count as f32 * spacing * smoothstep(0.0, 0.66, fold);
    let top = (head.bottom() + trace).min(area.bottom());
    Rect::from_min_max(pos2(area.left(), top), area.max)
}

/// Let DJ pick, or cut it short, and one suggestion at a time.
fn actions(app: &mut App, ui: &mut egui::Ui, area: Rect) {
    let colors = Colors::new(&app.palette);
    let locale = app.locale;
    let busy = app.dj.thinking();
    let compact = area.height() < 60.0;
    let speaking = VOICE.line().is_some();

    let first = Rect::from_min_size(area.min, vec2(121.0, area.height()));
    let label = if speaking {
        gettext(locale, "Skip speech")
    } else {
        gettext(locale, "Let DJ pick")
    };
    let (response, hover) = tile(ui, "dj-pick", first, &label);
    ui.painter().rect_filled(
        first,
        CornerRadius::same(16),
        colors.wash(0.135 + 0.09 * hover),
    );
    let mut caption = first.shrink(4.0);
    if !compact {
        let mark = pos2(first.center().x, first.top() + 21.0);
        logo(ui.painter(), colors, mark, 23.0, clock(ui.ctx()), 0.0);
        caption.min.y = first.top() + 34.0;
    }
    let sizes = [14.0, 13.0, 12.0, 11.0];
    let galley = fit(
        ui.painter(),
        &label,
        &sizes,
        caption.width(),
        caption.height(),
        colors.text,
    );
    let corner = caption.center() - galley.size() / 2.0;
    ui.painter().galley(corner, galley, colors.text);
    if response.clicked() {
        if speaking {
            app.actions.push(Action::SkipDjSpeech);
        } else if !busy {
            app.actions.push(Action::PlayDj);
        }
    }

    let next = Rect::from_center_size(pos2(area.right() - 17.0, area.center().y), vec2(36.0, 38.0));
    if icon(
        ui,
        colors,
        "dj-next-idea",
        next,
        Icon::ChevronRight,
        &gettext(locale, "More requests"),
    ) {
        app.dj.suggestion = app.dj.suggestion.wrapping_add(1);
    }
    let idea = if app.dj.suggestions.is_empty() {
        IDEAS[app.dj.suggestion % IDEAS.len()].to_owned()
    } else {
        app.dj.suggestions[app.dj.suggestion % app.dj.suggestions.len()].clone()
    };
    let card = Rect::from_min_max(
        pos2(first.right() + 10.0, area.top()),
        pos2(next.left() - 2.0, area.bottom()),
    );
    let (response, hover) = tile(ui, "dj-idea", card, &idea);
    ui.painter().rect(
        card,
        CornerRadius::same(16),
        colors.wash(0.035 + 0.08 * hover),
        Stroke::new(1.0, colors.wash(0.24 + 0.16 * hover)),
        StrokeKind::Inside,
    );
    let inside = card.shrink2(vec2(14.0, 5.0));
    let sizes = [15.0, 14.0, 13.0, 12.0];
    let galley = fit(
        ui.painter(),
        &idea,
        &sizes,
        inside.width(),
        inside.height(),
        colors.soft,
    );
    let corner = pos2(inside.left(), card.center().y - galley.size().y / 2.0);
    ui.painter().galley(corner, galley, colors.soft);
    if response.clicked() && !busy {
        app.dj.suggestion = app.dj.suggestion.wrapping_add(1);
        app.actions.push(Action::AskDj(idea));
    }
}

fn input(app: &mut App, ui: &mut egui::Ui, area: Rect, button: Rect) {
    let colors = Colors::new(&app.palette);
    let locale = app.locale;
    let waiting = app.dj.thinking();
    ui.painter()
        .rect_filled(area, CornerRadius::same(27), colors.tinted(0.02));
    let room = Rect::from_min_max(
        area.min + vec2(18.0, 0.0),
        pos2(button.left() - 8.0, area.bottom()),
    );
    let mut line = ui.new_child(
        UiBuilder::new()
            .max_rect(room)
            .layout(Layout::left_to_right(Align::Center)),
    );
    line.visuals_mut().selection.bg_fill = colors.accent.gamma_multiply(0.35);
    line.visuals_mut().text_cursor.stroke.color = colors.accent;
    let edit = egui::TextEdit::singleline(&mut app.dj.draft)
        .id(egui::Id::unique("dj-prompt"))
        .char_limit(MAX_PROMPT_CHARS)
        .hint_text(
            egui::RichText::new(gettext(locale, "Ask DJ for music…"))
                .color(colors.soft.gamma_multiply(0.6)),
        )
        .text_color(colors.text)
        .font(theme::regular(15.0))
        .frame(Frame::NONE)
        .desired_width(f32::INFINITY);
    let response = widgets::text_edit(&mut line, locale, edit);
    let ready = !waiting && !app.dj.draft.trim().is_empty();
    let mut send = false;
    if response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) {
        // Enter lets go of a single line; keep the caret for the next one.
        response.request_focus();
        send = ready;
    }

    let label = if waiting {
        gettext(locale, "DJ is choosing music")
    } else {
        gettext(locale, "Send request")
    };
    let (response, hover) = tile(ui, "dj-send", button, &label);
    let lit = ui.ctx().animate_bool_with_time(
        egui::Id::unique("dj-send-ready"),
        ready,
        motion::seconds(ui.ctx(), 0.18),
    );
    let center = button.center();
    ui.painter().circle_filled(
        center,
        20.0 + hover * lit,
        colors.wash(0.18).lerp_to_gamma(colors.accent, lit),
    );
    if waiting {
        let spin = clock(ui.ctx()) * 1.65 * TAU;
        ribbon(
            ui.painter(),
            &arc(center, 9.5, 2.4, 0.0, TAU, colors.wash(0.16)),
        );
        ribbon(
            ui.painter(),
            &arc(center, 9.5, 2.4, spin, 1.85, colors.accent),
        );
    } else {
        let stroke = Stroke::new(2.2, colors.wash(0.65).lerp_to_gamma(colors.on_accent, lit));
        let tip = center - vec2(0.0, 7.0);
        ui.painter()
            .line_segment([tip, center + vec2(0.0, 7.0)], stroke);
        ui.painter().line(
            vec![tip + vec2(-6.0, 6.0), tip, tip + vec2(6.0, 6.0)],
            stroke,
        );
    }
    if send || (ready && response.clicked()) {
        let text = std::mem::take(&mut app.dj.draft);
        app.actions.push(Action::AskDj(text));
    }
}

/// Something to click, painted by the caller, and how far it is hovered.
fn tile(ui: &egui::Ui, id: &str, rect: Rect, label: &str) -> (Response, f32) {
    let response = ui.interact(rect, egui::Id::unique(id), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    theme::focus_ring(ui, &response);
    let hover = ui
        .ctx()
        .animate_bool(response.id.with("hover"), response.hovered());
    (response, hover)
}

fn icon(ui: &egui::Ui, colors: Colors, id: &str, rect: Rect, icon: Icon, label: &str) -> bool {
    let (response, hover) = tile(ui, id, rect, label);
    theme::paint_icon(ui, icon, rect, 20.0, colors.wash(0.75 + 0.25 * hover));
    response.on_hover_text(label).clicked()
}

/// `text` at the first of `sizes` that fits, or cut short at the last.
fn fit(
    painter: &Painter,
    text: &str,
    sizes: &[f32],
    width: f32,
    height: f32,
    color: Color32,
) -> Arc<Galley> {
    let layout = |size: f32, rows: usize| {
        let ellipsis = Some(crate::bidi::ELLIPSIS);
        crate::bidi::layout(
            painter,
            text,
            theme::bold(size),
            color,
            width.max(1.0),
            rows,
            ellipsis,
        )
    };
    let mut last = layout(sizes[0], usize::MAX);
    let mut size = sizes[0];
    for next in &sizes[1..] {
        if last.size().y <= height && last.size().x <= width {
            return last;
        }
        size = *next;
        last = layout(size, usize::MAX);
    }
    if last.size().y <= height {
        return last;
    }
    let row = last.size().y / last.rows.len().max(1) as f32;
    layout(size, ((height / row) as usize).max(1))
}

/// Seconds for the drifting mark, still when less motion is asked for.
fn clock(ctx: &egui::Context) -> f32 {
    if motion::reduced(ctx) {
        0.0
    } else {
        // Wrapped, as an f32 grows coarse over days.
        ctx.input(|input| input.time % 3600.0) as f32
    }
}

/// How loud DJ is, eased: 0 while it is silent or paused.
fn voice_level(app: &App, ctx: &egui::Context) -> f32 {
    let heard = !motion::reduced(ctx)
        && app
            .now_playing()
            .is_some_and(|now| now.local && now.playing);
    let level = if heard { VOICE.level() } else { 0.0 };
    ctx.animate_value_with_time(egui::Id::unique("dj-voice-level"), level, 0.095)
}

fn smoothstep(from: f32, to: f32, x: f32) -> f32 {
    let t = ((x - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A rounded rectangle that fades from top to bottom, with soft edges.
fn gradient(painter: &Painter, rect: Rect, radius: f32, top: Color32, bottom: Color32) {
    if !rect.is_positive() {
        return;
    }
    let feather = 0.5 / painter.pixels_per_point();
    let radius = radius.min(rect.width().min(rect.height()) / 2.0);
    let ink =
        |y: f32| top.lerp_to_gamma(bottom, ((y - rect.top()) / rect.height()).clamp(0.0, 1.0));
    let inner = rect.shrink(radius);
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.center(), ink(rect.center().y));
    let corners = [
        inner.right_bottom(),
        inner.left_bottom(),
        inner.left_top(),
        inner.right_top(),
    ];
    let steps = 12;
    for (quarter, corner) in corners.into_iter().enumerate() {
        for step in 0..=steps {
            let turn = quarter as f32 + step as f32 / steps as f32;
            let out = Vec2::angled(turn * TAU / 4.0);
            let edge = corner + out * (radius - feather);
            mesh.colored_vertex(edge, ink(edge.y));
            mesh.colored_vertex(corner + out * (radius + feather), Color32::TRANSPARENT);
        }
    }
    let points = 4 * (steps as u32 + 1);
    for point in 0..points {
        let (a, b) = (1 + 2 * point, 1 + 2 * ((point + 1) % points));
        mesh.add_triangle(0, a, b);
        mesh.add_triangle(a, a + 1, b);
        mesh.add_triangle(a + 1, b + 1, b);
    }
    painter.add(Shape::mesh(mesh));
}

/// A point of a stroke with its width and colour there.
type Ink = (Pos2, f32, Color32);

/// A stroke whose width and colour change along the way, with soft edges. One
/// that ends where it starts is a ring.
fn ribbon(painter: &Painter, points: &[Ink]) {
    let [first, .., last] = points else {
        return;
    };
    let ring = first.0.distance(last.0) < 0.01;
    let feather = 0.5 / painter.pixels_per_point();
    let mut mesh = Mesh::default();
    for (index, (point, width, color)) in points.iter().enumerate() {
        let before = match index {
            0 if ring => points[points.len() - 2].0,
            0 => *point,
            _ => points[index - 1].0,
        };
        let after = match points.get(index + 1) {
            Some(next) => next.0,
            None if ring => points[1].0,
            None => *point,
        };
        let side = (after - before).normalized().rot90();
        let edge = (width / 2.0 - feather).max(0.0);
        let rim = width / 2.0 + feather;
        for (offset, ink) in [
            (-rim, Color32::TRANSPARENT),
            (-edge, *color),
            (edge, *color),
            (rim, Color32::TRANSPARENT),
        ] {
            mesh.colored_vertex(*point + side * offset, ink);
        }
        if index > 0 {
            let base = 4 * (index as u32 - 1);
            for strip in base..base + 3 {
                mesh.add_triangle(strip, strip + 1, strip + 4);
                mesh.add_triangle(strip + 1, strip + 5, strip + 4);
            }
        }
    }
    painter.add(Shape::mesh(mesh));
    if !ring {
        for (point, width, color) in [first, last] {
            painter.circle_filled(*point, width / 2.0, *color);
        }
    }
}

fn arc(center: Pos2, radius: f32, width: f32, start: f32, sweep: f32, color: Color32) -> Vec<Ink> {
    (0..=32)
        .map(|step| {
            let angle = start + sweep * step as f32 / 32.0;
            (center + Vec2::angled(angle) * radius, width, color)
        })
        .collect()
}

// The mark's centrelines, traced from Spotify's DJ artwork in a 568-unit
// square. Each cubic ends where the next starts.
const START: Vec2 = vec2(-112.0, -228.0);
const END: Vec2 = vec2(202.0, 167.0);
type Curve = [Vec2; 3];
const ECHO: [Curve; 4] = [
    [vec2(-72.0, -249.0), vec2(-35.0, -265.0), vec2(0.0, -265.0)],
    [vec2(97.0, -265.0), vec2(118.0, -149.0), vec2(194.0, -123.0)],
    [vec2(241.0, -105.0), vec2(259.0, -55.0), vec2(259.0, -4.0)],
    [vec2(259.0, 65.0), vec2(233.0, 129.0), END],
];

fn folded(inset: f32) -> [Curve; 4] {
    let d = vec2(-inset, inset);
    [
        [
            vec2(-5.0, -281.0),
            vec2(37.0, -260.0) + d,
            vec2(95.0, -165.0) + d,
        ],
        [
            vec2(122.0, -121.0) + d,
            vec2(141.0, -93.0) + d,
            vec2(178.0, -75.0) + d,
        ],
        [
            vec2(226.0, -51.0) + d,
            vec2(244.0, -14.0),
            vec2(244.0, 40.0),
        ],
        [vec2(244.0, 85.0), vec2(225.0, 138.0), END],
    ]
}

fn cubic(a: Vec2, [b, c, d]: Curve, t: f32) -> Vec2 {
    let u = 1.0 - t;
    a * (u * u * u) + b * (3.0 * u * u * t) + c * (3.0 * u * t * t) + d * (t * t * t)
}

/// Speech bends the loop like a liquid wave; at rest it settles into the
/// folded outline. The echo follows a beat later.
fn wave(p: Vec2, time: f32, level: f32, delay: f32) -> Vec2 {
    let phase = time * 1.9 - delay;
    let angle = p.angle();
    let swell = (3.0 * angle - phase).sin() + 0.34 * (2.0 * angle + phase * 0.72 + delay).sin();
    p * (1.0 + (0.005 + 0.050 * level) * swell)
}

/// DJ's mark: a loop folded over itself on a disc, in the theme's accent.
fn logo(painter: &Painter, colors: Colors, center: Pos2, size: f32, time: f32, level: f32) {
    let pulse = 0.012 * (time * 1.65).sin() + 0.016 * level;
    let scale = size * (1.0 + pulse) / 670.0;
    // At button sizes, leave a little more of the disc between the two strokes.
    let small = 1.0 - smoothstep(24.0, 92.0, size * painter.pixels_per_point());
    let width = (36.0 + 10.0 * small) * scale;
    painter.circle_filled(center, size / 2.0, colors.tinted(0.26));
    ribbon(
        painter,
        &arc(
            center - vec2(8.0, 0.0) * scale,
            284.0 * scale,
            32.0 * scale,
            -1.52,
            1.52,
            colors.tinted(0.42),
        ),
    );
    let place = |p: Vec2, delay: f32| center + wave(p, time, level, delay) * scale;
    let loop_: Vec<Ink> = (0..=48)
        .map(|step| {
            let angle = 0.67 + 3.60 * step as f32 / 48.0;
            let point = vec2(-1.0, 6.0) + Vec2::angled(angle) * 259.0;
            (place(point, 0.0), width, colors.glow)
        })
        .collect();
    ribbon(painter, &loop_);
    for (curves, color, width, delay) in [
        (ECHO, colors.tinted(0.72), 35.0 * scale, 0.55),
        (folded(18.0 * small), colors.glow, width, 0.0),
    ] {
        let mut from = START;
        let mut points = vec![(place(from, delay), width, color)];
        for curve in curves {
            points.extend((1..=12).map(|step| {
                let point = cubic(from, curve, step as f32 / 12.0);
                (place(point, delay), width, color)
            }));
            from = curve[2];
        }
        ribbon(painter, &points);
    }
}

/// Three hoops turning in space while DJ thinks.
fn orbit(painter: &Painter, colors: Colors, center: Pos2, size: f32, time: f32) {
    let spin = time * (TAU / 4.8);
    // Seen slightly off-axis, so the openings change in depth.
    let (sin, cos) = (spin + 0.72).sin_cos();
    let (sin_pitch, cos_pitch) = 0.065_f32.sin_cos();
    let across = vec2(cos, sin * cos_pitch);
    let along = vec2(-sin, cos * cos_pitch);
    let depth = vec2(0.0, sin_pitch);
    let (sin_tilt, cos_tilt) = 0.75_f32.sin_cos();
    let minor = along * cos_tilt - depth * sin_tilt;
    let spacing = (along * sin_tilt + depth * cos_tilt) * (size * 0.245);
    let radius = size * 0.36;
    let highlight = vec2(0.005, 0.01) * size;
    let rings = [
        (center - spacing, colors.tinted(0.45), colors.tinted(0.75)),
        (center, colors.tinted(0.70), colors.accent),
        (
            center + spacing,
            colors.accent,
            colors.accent.lerp_to_gamma(colors.text, 0.5),
        ),
    ];
    for (center, far, near) in rings {
        // Each hoop is finished before the next one is drawn over it.
        for (center, weight, shade) in [(center, 1.0, 0.33), (center - highlight, 0.76, 0.0)] {
            let hoop: Vec<Ink> = (0..=48)
                .map(|step| {
                    let angle = step as f32 * TAU / 48.0;
                    let (y, x) = angle.sin_cos();
                    let light = 0.5 - 0.34 * y + 0.16 * (angle - spin).cos();
                    (
                        center + (across * x + minor * y) * radius,
                        size * (0.10 - 0.009 * y) * weight,
                        far.lerp_to_gamma(near, light)
                            .lerp_to_gamma(colors.base, shade),
                    )
                })
                .collect();
            ribbon(painter, &hoop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_grows_from_the_orb_into_its_place() {
        for screen in [vec2(1000.0, 800.0), vec2(620.0, 420.0)] {
            let screen = Rect::from_min_size(Pos2::ZERO, screen);
            for x in [40.0, screen.center().x, screen.right() - 40.0] {
                let home =
                    Rect::from_center_size(pos2(x, screen.bottom() - 44.0), Vec2::splat(ORB));
                let target = panel_rect(home, screen);
                assert!(screen.contains_rect(target), "{target:?} in {screen:?}");
                assert!(target.bottom() < home.top());
                assert_eq!(grown(home, target, 0.0).0, home);
                assert_eq!(grown(home, target, 1.0), (target, RADIUS));
                for step in 1..100 {
                    let (body, radius) = grown(home, target, step as f32 / 100.0);
                    assert!(body.is_positive());
                    assert!(body.width().min(body.height()) >= 2.0 * radius - 0.01);
                }
            }
        }
    }

    #[test]
    fn speech_bends_the_mark_within_its_disc() {
        for step in 0..240 {
            for turn in 0..72 {
                let point = Vec2::angled(turn as f32 * TAU / 72.0) * 281.0;
                let moved = wave(point, step as f32 / 24.0, 1.0, 0.55);
                assert!(moved.length() <= 306.0);
            }
        }
    }

    #[test]
    fn a_failed_request_selects_no_music() {
        let locale = Locale::English;
        let mut chat = crate::dj::Chat::default();
        chat.ask("jazz", 0);
        assert_eq!(steps(&chat.thought.unwrap(), locale).len(), 2);
        chat.say(Message::Failed(Failure::NothingFound));
        assert_eq!(
            steps(&chat.thought.unwrap(), locale),
            ["Request sent".to_owned()]
        );
        assert_eq!(seconds(Duration::ZERO, locale), "0.1s");
        assert_eq!(seconds(Duration::from_millis(3240), locale), "3.2s");
    }
}
