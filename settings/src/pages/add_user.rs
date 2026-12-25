// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Add User in Users & Groups. buntd-setup creates the account, with the same rules as the first one
//! (greeter/src/account.rs). It asks polkit for an administrator, so this program needs no rights.

use std::{cell::Cell, rc::Rc};

use bunt_greeter::{
    account::{self, Invalid},
    setup,
};
use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gio, glib, prelude::*};

use super::Context;
use crate::widgets::{BadgeSize, Sheet, Tint, badge};

/// The user types a password for polkit in this time
const TIMEOUT: i32 = 10 * 60 * 1000;

/// What the user typed
#[derive(Clone, Default, PartialEq, Eq)]
struct Form {
    full_name: String,
    account_name: String,
    password: String,
    verify: String,
}

/// The first problem of the form, as a message. The service checks everything again
fn problem(form: &Form) -> Option<&'static str> {
    let check = account::check_full_name(&form.full_name)
        .map(|_| ())
        .and_then(|()| account::check_account_name(&form.account_name))
        .and_then(|()| account::check_password(&form.password));
    match check {
        Err(invalid) => Some(invalid_text(invalid)),
        Ok(()) if form.password != form.verify => Some("users-add-password-mismatch"),
        Ok(()) => None,
    }
}

fn invalid_text(invalid: Invalid) -> &'static str {
    match invalid {
        Invalid::FullName => "users-add-invalid-full-name",
        Invalid::AccountName => "users-add-invalid-account-name",
        Invalid::AccountNameTaken => "users-add-name-taken",
        Invalid::PasswordTooShort => "users-add-password-short",
        Invalid::Password => "users-add-password-invalid",
    }
}

fn error_text(tr: &Translations, err: &glib::Error) -> String {
    let name = gio::DBusError::remote_error(err);
    let name = name
        .as_deref()
        .and_then(|name| name.strip_prefix(setup::ERROR_PREFIX))
        .and_then(|name| name.strip_prefix('.'));
    match name {
        Some("AccessDenied") => tr.get("users-add-denied"),
        Some(name) if Invalid::from_error_name(name).is_some() => tr.get(invalid_text(
            Invalid::from_error_name(name).expect("just checked"),
        )),
        _ => {
            let mut args = FluentArgs::new();
            args.set("error", crate::dbus::message(err));
            tr.get_with("users-add-failed", &args)
        }
    }
}

async fn add(form: &Form, administrator: bool) -> Result<(), glib::Error> {
    let bus = crate::dbus::system().await?;
    bus.call_future(
        Some(setup::BUS_NAME),
        setup::OBJECT_PATH,
        setup::BUS_NAME,
        "AddUser",
        Some(
            &(
                form.full_name.trim(),
                form.account_name.as_str(),
                form.password.as_str(),
                administrator,
            )
                .to_variant(),
        ),
        None,
        gio::DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION,
        TIMEOUT,
    )
    .await
    .map(|_| ())
}

/// `added` gets the account name and the full name
pub fn open(context: &Rc<Context>, added: impl Fn(&str, &str) + 'static) {
    let tr = &context.tr;
    let sheet = Sheet::new(
        context.window().as_ref(),
        Some(&badge("list-add-symbolic", Tint::Blue, BadgeSize::Medium)),
        &tr.get("users-add-title"),
        Some(&tr.get("users-add-description")),
        Some(&tr.get("users-add-cancel")),
        &tr.get("users-add-confirm"),
    );
    let full_name = sheet.add_entry(&tr.get("users-add-full-name"), false);
    let account_name = sheet.add_entry(&tr.get("users-account-name"), false);
    let password = sheet.add_entry(&tr.get("users-add-password"), true);
    let verify = sheet.add_entry(&tr.get("users-verify-password"), true);
    let administrator = gtk::CheckButton::with_label(&tr.get("users-add-admin"));
    sheet.content.append(&administrator);
    let error = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(44)
        .visible(false)
        .css_classes(["password-error"])
        .build();
    sheet.content.append(&error);

    // The account name follows the full name until somebody changes it
    let own = Rc::new(Cell::new(false));
    let suggesting = Rc::new(Cell::new(false));
    full_name.connect_changed({
        let (account_name, own, suggesting) =
            (account_name.clone(), own.clone(), suggesting.clone());
        move |entry| {
            if !own.get() {
                suggesting.set(true);
                account_name.set_text(&account::suggest_account_name(&entry.text()));
                suggesting.set(false);
            }
        }
    });
    account_name.connect_changed(move |entry| {
        if !suggesting.get() {
            own.set(!entry.text().is_empty());
        }
    });

    let context = context.clone();
    let window = sheet.window.clone();
    let added = Rc::new(added);
    sheet.confirm.connect_clicked(move |confirm| {
        let form = Form {
            full_name: full_name.text().into(),
            account_name: account_name.text().into(),
            password: password.text().into(),
            verify: verify.text().into(),
        };
        if let Some(problem) = problem(&form) {
            error.set_text(&context.tr.get(problem));
            error.set_visible(true);
            return;
        }
        error.set_visible(false);
        confirm.set_sensitive(false);
        let administrator = administrator.is_active();
        let (context, window, added) = (context.clone(), window.clone(), added.clone());
        let (error, confirm) = (error.clone(), confirm.clone());
        glib::spawn_future_local(async move {
            let result = add(&form, administrator).await;
            confirm.set_sensitive(true);
            match result {
                Ok(()) => {
                    window.close();
                    let name = form.full_name.trim();
                    let mut args = FluentArgs::new();
                    args.set("name", name.to_owned());
                    context.notify(&context.tr.get_with("users-added", &args));
                    added(&form.account_name, name);
                }
                Err(err) => {
                    error.set_text(&error_text(&context.tr, &err));
                    error.set_visible(true);
                }
            }
        });
    });
    sheet.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_is_wrong_before_it_asks_for_an_administrator() {
        let good = Form {
            full_name: "Ann Lee".into(),
            account_name: "annlee".into(),
            password: "a long password".into(),
            verify: "a long password".into(),
        };
        assert_eq!(problem(&good), None);
        let with = |change: fn(&mut Form)| {
            let mut form = good.clone();
            change(&mut form);
            problem(&form)
        };
        assert_eq!(
            with(|form| form.full_name = "a:b".into()),
            Some("users-add-invalid-full-name")
        );
        assert_eq!(
            with(|form| form.account_name = "Ann".into()),
            Some("users-add-invalid-account-name")
        );
        assert_eq!(
            with(|form| form.password.clear()),
            Some("users-add-password-short")
        );
        assert_eq!(
            with(|form| form.verify = "another".into()),
            Some("users-add-password-mismatch")
        );
    }
}
