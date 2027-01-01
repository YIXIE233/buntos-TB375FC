// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Who logged in last. The login screen starts with this user, so that one touch or the password is
//! enough for a person who comes back. Only the name, in the state folder of the login screen user.

use std::{fs, io, path::PathBuf};

use gtk4::glib;

fn path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| glib::home_dir().join(".local/state"))
        .join("bunt-greeter/last-user")
}

/// The place of this user in the list. The first one if nobody is known, or if the account is gone
pub fn index<'a>(mut names: impl Iterator<Item = &'a str>) -> usize {
    let last = fs::read_to_string(path()).unwrap_or_default();
    position(&mut names, &last)
}

fn position<'a>(names: &mut impl Iterator<Item = &'a str>, last: &str) -> usize {
    let last = last.trim();
    names.position(|name| name == last).unwrap_or(0)
}

/// A login must not fail or wait because of this
pub fn remember(name: &str) {
    if let Err(err) = write(name) {
        eprintln!("bunt-greeter: cannot remember the user: {err}");
    }
}

fn write(name: &str) -> io::Result<()> {
    let path = path();
    if fs::read_to_string(&path).is_ok_and(|last| last.trim() == name) {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    // a power cut leaves the old name or the new one
    let new = path.with_extension("new");
    fs::write(&new, format!("{name}\n"))?;
    fs::rename(&new, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_user_comes_first() {
        let place = |last| position(&mut ["ann", "bob"].into_iter(), last);
        assert_eq!(place("bob\n"), 1);
        assert_eq!(place("ann"), 0);
        for last in ["", "\n", "eve\n", "bo", "bob ann"] {
            assert_eq!(place(last), 0, "{last:?}");
        }
        assert_eq!(position(&mut [].into_iter(), "bob"), 0);
    }
}
