// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Finds the app of a process. An app can give GeoClue any name, so what the process is counts first

use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use gio::{glib, prelude::*};

/// Programs that run a script: the script is the app
const INTERPRETERS: [&str; 8] = [
    "python", "gjs", "perl", "ruby", "node", "bash", "dash", "sh",
];

/// Who uses the location
#[derive(Clone, Debug)]
pub enum Who {
    /// An installed app
    App(gio_unix::DesktopAppInfo),
    /// The desktop portal asks for an app, and does not say for which one
    Portal,
    /// A program without a desktop file, with its name
    Program(String),
}

impl Who {
    /// `name` is what the process told GeoClue
    pub(crate) fn find(pid: u32, name: &str) -> Self {
        let process = Process::read(pid);
        if process
            .exe
            .as_deref()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "xdg-desktop-portal")
        {
            return Self::Portal;
        }
        process
            .flatpak
            .as_deref()
            .and_then(desktop)
            .or_else(|| process.launched_as(pid).and_then(|id| desktop(&id)))
            .or_else(|| by_program(&process.programs()))
            .or_else(|| desktop(name))
            .map_or_else(|| Self::Program(process.name(name)), Self::App)
    }

    /// The name of its desktop file without .desktop
    pub fn id(&self) -> Option<String> {
        match self {
            Self::App(info) => {
                let id = info.id()?;
                Some(id.trim_end_matches(".desktop").to_owned())
            }
            _ => None,
        }
    }

    /// The name for the user. None for the portal
    pub fn name(&self) -> Option<String> {
        match self {
            Self::App(info) => Some(info.name().into()),
            Self::Program(name) => Some(name.clone()),
            Self::Portal => None,
        }
    }

    pub fn icon(&self) -> gio::Icon {
        match self {
            Self::App(info) => info.icon(),
            _ => None,
        }
        .unwrap_or_else(|| gio::ThemedIcon::new("application-x-executable").upcast())
    }
}

/// The installed app with this ID, with or without .desktop
pub fn desktop(id: &str) -> Option<gio_unix::DesktopAppInfo> {
    let id = id.trim_end_matches(".desktop");
    // A name from another process, not a path
    if id.is_empty() || id.contains('/') {
        return None;
    }
    gio_unix::DesktopAppInfo::new(&format!("{id}.desktop"))
}

/// What /proc says about a process of the same user
#[derive(Default)]
struct Process {
    exe: Option<PathBuf>,
    arguments: Vec<Vec<u8>>,
    environment: Vec<u8>,
    flatpak: Option<String>,
}

impl Process {
    fn read(pid: u32) -> Self {
        let folder = PathBuf::from(format!("/proc/{pid}"));
        let split = |bytes: Vec<u8>| bytes.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
        let info = glib::KeyFile::new();
        // Flatpak puts this file into each sandbox, also into that of its D-Bus proxy
        let flatpak = info
            .load_from_file(folder.join("root/.flatpak-info"), glib::KeyFileFlags::NONE)
            .ok()
            .and_then(|()| info.string("Application", "name").ok())
            .map(Into::into);
        Self {
            exe: fs::read_link(folder.join("exe")).ok(),
            arguments: fs::read(folder.join("cmdline"))
                .map(split)
                .unwrap_or_default(),
            environment: fs::read(folder.join("environ")).unwrap_or_default(),
            flatpak,
        }
    }

    /// The desktop file that GLib started this process from. A child has the same variables, but another number
    fn launched_as(&self, pid: u32) -> Option<String> {
        let value = |key: &str| {
            self.environment.split(|b| *b == 0).find_map(|entry| {
                let value = entry.strip_prefix(key.as_bytes())?.strip_prefix(b"=")?;
                std::str::from_utf8(value).ok()
            })
        };
        if value("GIO_LAUNCHED_DESKTOP_FILE_PID")? != pid.to_string() {
            return None;
        }
        let file = Path::new(value("GIO_LAUNCHED_DESKTOP_FILE")?);
        Some(file.file_name()?.to_str()?.to_owned())
    }

    fn argument(&self, index: usize) -> Option<&Path> {
        let argument = self.arguments.get(index)?;
        Some(Path::new(OsStr::from_bytes(argument))).filter(|path| path.is_absolute())
    }

    /// The files that this process runs: of an interpreter the script, else the program
    fn programs(&self) -> Vec<PathBuf> {
        let file = self.exe.as_deref().and_then(Path::file_name);
        let file = file.and_then(OsStr::to_str).unwrap_or_default();
        // python3.13, not pythonista
        let version = |rest: &str| rest.chars().all(|c| c.is_ascii_digit() || c == '.');
        if INTERPRETERS
            .iter()
            .any(|name| file.strip_prefix(name).is_some_and(version))
        {
            return self.argument(1).map(Path::to_owned).into_iter().collect();
        }
        let exe = self.exe.clone().into_iter();
        exe.chain(self.argument(0).map(Path::to_owned)).collect()
    }

    fn name(&self, given: &str) -> String {
        self.programs()
            .first()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| given.to_owned())
    }
}

/// The installed app that starts one of these programs. One that the user can see in the list of apps comes first
fn by_program(programs: &[PathBuf]) -> Option<gio_unix::DesktopAppInfo> {
    let real = |path: &Path| fs::canonicalize(path).ok();
    let programs: Vec<PathBuf> = programs.iter().filter_map(|path| real(path)).collect();
    if programs.is_empty() {
        return None;
    }
    let mut found: Vec<gio_unix::DesktopAppInfo> = gio::AppInfo::all()
        .into_iter()
        .filter_map(|info| info.downcast().ok())
        .filter(|info: &gio_unix::DesktopAppInfo| {
            let program = info.executable();
            let path = if program.is_absolute() {
                Some(program)
            } else {
                glib::find_program_in_path(program)
            };
            path.and_then(|path| real(&path))
                .is_some_and(|path| programs.contains(&path))
        })
        .collect();
    found.sort_by_key(|info| !info.should_show());
    found.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(exe: &str, arguments: &[&str], environment: &[&str]) -> Process {
        Process {
            exe: Some(exe.into()),
            arguments: arguments.iter().map(|a| a.as_bytes().to_vec()).collect(),
            environment: environment.join("\0").into_bytes(),
            flatpak: None,
        }
    }

    #[test]
    fn a_child_is_not_the_app_that_started_it() {
        let app = process(
            "/usr/bin/maps",
            &["maps"],
            &[
                "GIO_LAUNCHED_DESKTOP_FILE_PID=70",
                "GIO_LAUNCHED_DESKTOP_FILE=/usr/share/applications/org.example.Maps.desktop",
            ],
        );
        assert_eq!(
            app.launched_as(70).as_deref(),
            Some("org.example.Maps.desktop")
        );
        assert_eq!(app.launched_as(71), None);
        assert_eq!(process("/usr/bin/maps", &[], &[]).launched_as(70), None);
    }

    #[test]
    fn a_script_is_the_app_and_not_its_interpreter() {
        let script = process(
            "/usr/bin/python3.13",
            &["/usr/bin/python3", "/usr/bin/gps-tool"],
            &[],
        );
        assert_eq!(script.programs(), [PathBuf::from("/usr/bin/gps-tool")]);
        assert_eq!(script.name("given"), "gps-tool");
        let console = process("/usr/bin/python3.13", &["python3"], &[]);
        assert_eq!(console.name("given"), "given");
        let app = process(
            "/usr/lib/shotgun/shotgun",
            &["/usr/bin/shotgun", "/tmp/x"],
            &[],
        );
        assert_eq!(
            app.programs(),
            [
                PathBuf::from("/usr/lib/shotgun/shotgun"),
                "/usr/bin/shotgun".into()
            ]
        );
    }

    #[test]
    fn a_name_cannot_be_a_path() {
        assert!(desktop("../../home/me/x").is_none());
        assert!(desktop("").is_none());
    }
}
