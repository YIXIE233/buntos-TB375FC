// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fingerprint card, the last part of the first setup together with the face card (first_run_face.rs). The session
//! shows it one time, at the first login of a new account (/usr/libexec/buntos/first-run → `bunt-settings
//! --first-run-fingerprint`).
//!
//! Why here, and not in the setup of the login screen: the setup ends with the automatic login, so for the user this is
//! the next step. But here the caller is the new account itself, and it proves its own password. A step in the login
//! screen would need a way for the user of the login screen (_greetd) to add a finger to an account that exists, and
//! such a way would open each account.
//!
//! - Without the reader, or with a finger already there, it shows nothing and ends
//! - [Set Up Later], Escape or closing ends it. It does not come again: Users & Groups can do the same at any time

use std::rc::Rc;

use bunt_i18n::Translations;
use gtk4::{self as gtk, glib, prelude::*};

use crate::{
    pages::{
        Context,
        face::{buttons_row, centered_label},
        fingerprint::{self, Glyph, State, Target},
    },
    widgets::{Notice, description_label},
};

/// The same as the face card
const WIDTH: i32 = 580;

pub fn show(app: &gtk::Application, tr: &Rc<Translations>) {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(tr.get("fingerprint-heading"))
        .default_width(WIDTH)
        .resizable(false)
        .css_classes(["sheet", "first-run-face"])
        .build();
    let titlebar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    titlebar.set_visible(false);
    window.set_titlebar(Some(&titlebar));
    crate::window::follow_color_scheme(&window);

    let page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .css_classes(["first-run-face-page"])
        .build();
    page.append(&Glyph::new(120).area);
    page.append(&centered_label(
        "first-run-face-title",
        &tr.get("fingerprint-first-run-title"),
    ));
    page.append(&centered_label(
        "face-sheet-text",
        &tr.get("fingerprint-first-run-text"),
    ));
    let footnote = gtk::Box::builder()
        .spacing(12)
        .css_classes(["first-run-face-footnote"])
        .build();
    let shield = gtk::Image::from_icon_name("security-high-symbolic");
    shield.set_valign(gtk::Align::Start);
    footnote.append(&shield);
    let text = description_label(&tr.get("fingerprint-footnote"));
    text.set_hexpand(true);
    footnote.append(&text);
    page.append(&footnote);

    let buttons = buttons_row();
    buttons.add_css_class("first-run-face-buttons");
    let later = gtk::Button::with_label(&tr.get("fingerprint-later"));
    let add = gtk::Button::builder()
        .label(tr.get("fingerprint-first-run-add"))
        .css_classes(["suggested-action"])
        .build();
    buttons.append(&later);
    buttons.append(&add);
    page.append(&buttons);
    window.set_child(Some(&page));
    window.set_default_widget(Some(&add));
    // Without this, Enter would press the first button: later
    GtkWindowExt::set_focus(&window, Some(&add));

    let context = Rc::new(Context::new(tr.clone(), Notice::new(), window.upcast_ref()));
    // The group is not on the screen: it only reads the state and opens the sheet
    let hidden = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let section = fingerprint::build(&context, &hidden, Target::me());
    let weak = window.downgrade();
    section.on_state(move |state| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if shows(state) {
            window.present();
        } else {
            // close() does nothing for a window that never was on the screen (see first_run_face.rs)
            window.destroy();
        }
    });

    let weak = window.downgrade();
    later.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let opener = Rc::downgrade(&section);
    add.connect_clicked(move |_| {
        if let Some(section) = opener.upgrade() {
            section.open_enroll(false);
        }
    });
    window.connect_destroy(move |_| {
        let _ = (&section, &hidden);
    });
    let escape = gtk::ShortcutController::new();
    escape.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Escape"),
        Some(gtk::CallbackAction::new(|widget, _| {
            if let Some(window) = widget.downcast_ref::<gtk::Window>() {
                window.close();
            }
            glib::Propagation::Stop
        })),
    ));
    window.add_controller(escape);
}

/// Only while no finger is set up. After the sheet closed, the group reads the state again: a new finger ends the card,
/// and a cancelled sheet leaves it
fn shows(state: State) -> bool {
    match state {
        State::Empty => true,
        State::Unavailable | State::Enrolled => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_shows_only_with_a_reader_and_without_a_finger() {
        assert!(shows(State::Empty));
        assert!(!shows(State::Enrolled));
        assert!(!shows(State::Unavailable));
    }
}
