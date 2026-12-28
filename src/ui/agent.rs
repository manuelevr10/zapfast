//! The window that asks before an agent's message or reaction goes out.

use egui::{CornerRadius, Margin, Stroke};

use crate::agent::{Change, reveal};
use crate::app::App;
use crate::i18n::gettext;
use crate::theme;

pub(super) fn show(app: &mut App, ctx: &egui::Context) {
    if app.app_lock.is_locked() {
        return;
    }
    let Some(job) = &app.agent_pending else {
        return;
    };
    let locale = app.locale;
    let palette = app.palette;
    let account = job.account_label.clone();
    let number = job
        .chat
        .strip_suffix("@s.whatsapp.net")
        .map(|number| format!("+{number}"))
        .unwrap_or_else(|| job.chat.clone());
    let recipient = format!("{}  {number}", reveal(&job.chat_name));
    let (heading, context, body, button) = match &job.change {
        Change::Send { text, reply_to } => (
            gettext(locale, "An AI agent wants to send a message"),
            reply_to.as_ref().map(|(_, quoted)| reveal(quoted)),
            reveal(text),
            gettext(locale, "Send"),
        ),
        Change::React { quoted, emoji, .. } => (
            gettext(locale, "An AI agent wants to react to a message"),
            Some(reveal(quoted)),
            if emoji.is_empty() {
                gettext(locale, "Remove the reaction").into_owned()
            } else {
                emoji.clone()
            },
            gettext(locale, "Allow"),
        ),
        Change::SendFile {
            path,
            size,
            caption,
            document,
        } => {
            let mut body = reveal(&path.display().to_string());
            body.push_str(&format!("\n{} KB", size.div_ceil(1024)));
            if *document {
                body.push_str(&format!(" · {}", gettext(locale, "Document")));
            }
            if !caption.is_empty() {
                body.push_str("\n\n");
                body.push_str(&reveal(caption));
            }
            (
                gettext(locale, "An AI agent wants to send a file"),
                None,
                body,
                gettext(locale, "Send"),
            )
        }
        Change::Draft { .. } | Change::Download { .. } => return,
    };
    let mut answer = None;
    let frame = egui::Frame::new()
        .fill(palette.overlay)
        .stroke(Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(theme::RADIUS + 4))
        .inner_margin(Margin::same(22))
        .shadow(palette.modal_shadow());
    egui::Modal::new(egui::Id::unique("agent-confirm"))
        .frame(frame)
        .backdrop_color(palette.shadow)
        .show(ctx, |ui| {
            ui.set_width(400.0_f32.min((ui.ctx().content_rect().width() - 48.0).max(180.0)));
            let small = theme::regular(13.0);
            theme::paragraph(ui, heading.as_ref(), theme::regular(16.0), palette.text);
            ui.add_space(8.0);
            let from = format!("{}: {account}", gettext(locale, "From"));
            theme::paragraph(ui, from, small.clone(), palette.secondary);
            let to = format!("{}: {recipient}", gettext(locale, "To"));
            theme::paragraph(ui, to, theme::regular(13.5), palette.text);
            if let Some(context) = context {
                ui.add_space(6.0);
                let about = format!("> {context}");
                theme::paragraph(ui, about, small.clone(), palette.secondary);
            }
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
                    theme::paragraph(ui, body, theme::regular(14.0), palette.text);
                });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // Only a mouse click allows: a key pressed while typing in
                // the chat must never send anything.
                if theme::pill_button(ui, &palette, &button, true)
                    .clicked_by(egui::PointerButton::Primary)
                {
                    answer = Some(true);
                }
                if theme::pill_button(ui, &palette, &gettext(locale, "Deny"), false).clicked() {
                    answer = Some(false);
                }
            });
        });
    if let Some(allow) = answer {
        app.answer_agent(allow);
    }
}
