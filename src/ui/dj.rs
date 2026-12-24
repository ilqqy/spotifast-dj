//! The DJ tab of the queue panel: ask Spotify's DJ for music in words.

use egui::{Align, CornerRadius, Frame, Key, Layout, Margin};

use crate::app::App;
use crate::dj::{Failure, MAX_PROMPT_CHARS, Message};
use crate::i18n::{Locale, gettext};
use crate::made_for_you::DJ_URI;
use crate::model::Action;
use crate::theme::{self, Icon, Palette};

use super::widgets;

/// Shown until Spotify's own suggestions arrive, and when it has none.
const IDEAS: [&str; 4] = [
    "Calm music for late-night coding",
    "Something upbeat I haven't heard before",
    "Rock from the 2000s",
    "Change the vibe",
];

pub fn contents(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::bottom("dj-input")
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().inner_margin(Margin {
            top: 8,
            ..Margin::ZERO
        }))
        .show(ui, |ui| input(app, ui));
    crate::autoscroll::show(
        ui,
        "dj-chat-scroll",
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .content_margin(egui::Margin {
                left: 0,
                right: 12,
                top: 0,
                bottom: 0,
            }),
        egui::Vec2b::new(false, true),
        |ui| conversation(app, ui),
    );
}

fn conversation(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    if app.dj.messages.is_empty() {
        ui.add_space(8.0);
        paragraph(
            ui,
            &gettext(
                locale,
                "Tell DJ what you feel like hearing: a mood, a genre, an artist, or what you are doing.",
            ),
            palette.secondary,
        );
        ui.add_space(12.0);
        ideas(app, ui);
        return;
    }
    for message in &app.dj.messages {
        match message {
            Message::Asked(text) => bubble(ui, &palette, text, true),
            Message::Said(text) => bubble(ui, &palette, text, false),
            Message::Playing => {
                bubble(ui, &palette, &gettext(locale, "Here you go."), false);
            }
            Message::Superseded => paragraph(
                ui,
                &gettext(locale, "You picked something else, so DJ left it playing."),
                palette.secondary,
            ),
            Message::Failed(failure) => {
                paragraph(ui, &failure_text(*failure, locale), palette.secondary);
            }
        }
        ui.add_space(8.0);
    }
    if app.dj.waiting() {
        ui.horizontal(|ui| {
            theme::spinner(ui, 16.0, palette.secondary);
            theme::subtle(ui, &palette, &gettext(locale, "DJ is picking songs…"));
        });
        ui.add_space(8.0);
    }
}

fn failure_text(failure: Failure, locale: Locale) -> std::borrow::Cow<'static, str> {
    match failure {
        Failure::NotConnected => gettext(
            locale,
            "DJ needs playback on this computer, and it isn't connected.",
        ),
        Failure::Unavailable => {
            gettext(locale, "Spotify doesn't offer DJ requests to this account.")
        }
        Failure::NothingFound => gettext(locale, "DJ found nothing for that. Try other words."),
        Failure::TimedOut => gettext(locale, "DJ took too long to answer. Try again."),
        Failure::Other => gettext(locale, "DJ couldn't take the request. Try again."),
    }
}

fn ideas(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let mut picked = None;
    if app.dj.suggestions.is_empty() {
        for idea in IDEAS {
            if idea_button(ui, &palette, idea) {
                picked = Some(idea.to_string());
            }
        }
    } else {
        for idea in app.dj.suggestions.iter().take(6) {
            if idea_button(ui, &palette, idea) {
                picked = Some(idea.clone());
            }
        }
    }
    if let Some(text) = picked {
        app.actions.push(Action::AskDj(text));
    }
}

fn idea_button(ui: &mut egui::Ui, palette: &Palette, text: &str) -> bool {
    let button = egui::Button::new(
        egui::RichText::new(text)
            .font(theme::medium(13.0))
            .color(palette.text),
    )
    .wrap()
    .fill(palette.surface)
    .corner_radius(CornerRadius::same(14));
    let clicked = ui.add(button).clicked();
    ui.add_space(4.0);
    clicked
}

fn paragraph(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(theme::regular(13.0))
                .color(color),
        )
        .wrap(),
    );
}

/// The listener's words on the right, DJ's on the left.
fn bubble(ui: &mut egui::Ui, palette: &Palette, text: &str, mine: bool) {
    let (align, fill, color) = if mine {
        (Align::Max, palette.accent, palette.on_accent)
    } else {
        (Align::Min, palette.surface, palette.text)
    };
    ui.with_layout(Layout::top_down(align), |ui| {
        ui.set_max_width(ui.available_width());
        Frame::new()
            .fill(fill)
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_max_width((ui.available_width() * 0.85).max(80.0));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .font(theme::regular(14.0))
                            .color(color),
                    )
                    .wrap()
                    .selectable(true),
                );
            });
    });
}

fn input(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let waiting = app.dj.waiting();
    let field = egui::Id::unique("dj-prompt");
    let mut send = false;
    ui.horizontal(|ui| {
        // DJ on its own terms: a new set, as its card on Home starts.
        if theme::soft_button(
            ui,
            &palette,
            Some(Icon::Sparkles),
            &gettext(locale, "Let DJ pick"),
            false,
        )
        .clicked()
        {
            app.actions.push(Action::PlayDj);
        }
        if !app.dj.messages.is_empty()
            && theme::soft_button(ui, &palette, None, &gettext(locale, "Clear chat"), false)
                .clicked()
        {
            app.actions.push(Action::ClearDjChat);
        }
    });
    ui.add_space(8.0);
    Frame::new()
        .fill(palette.surface)
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ready = !waiting && !app.dj.draft.trim().is_empty();
                ui.add_enabled_ui(ready, |ui| {
                    send = theme::icon_button(
                        ui,
                        Icon::ArrowRight,
                        18.0,
                        if ready { palette.accent } else { palette.dim },
                        palette.text,
                        &gettext(locale, "Send"),
                    )
                    .clicked();
                });
                let edit = egui::TextEdit::singleline(&mut app.dj.draft)
                    .id(field)
                    .char_limit(MAX_PROMPT_CHARS)
                    .hint_text(
                        egui::RichText::new(gettext(locale, "Ask DJ for anything"))
                            .color(palette.dim),
                    )
                    .font(theme::regular(14.0))
                    .frame(Frame::NONE)
                    .desired_width(f32::INFINITY);
                let response = widgets::text_edit(ui, locale, edit);
                if response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) {
                    // Enter lets go of a single line; keep the caret for the next one.
                    response.request_focus();
                    send |= ready;
                }
            });
        });
    if send {
        let text = std::mem::take(&mut app.dj.draft);
        app.actions.push(Action::AskDj(text));
    }
}

/// Whether DJ is what plays, for the button that opens this tab.
pub fn playing(app: &App) -> bool {
    app.playing_context_uri().as_deref() == Some(DJ_URI)
}
