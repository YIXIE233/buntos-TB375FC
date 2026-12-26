// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 내장 화면의 밝기와 자동 밝기. 제어 센터의 디스플레이 막대와 자동 밝기 단추가 쓴다. 밝기는
//! /sys/class/backlight에서 읽고 logind로 바꾼다. 자동 밝기는 조도 센서를 읽는 사용자 서비스
//! (buntos-auto-brightness)이고, 시스템 설정의 디스플레이 페이지와 같은 스위치다.
//!
//! The brightness keys act as a hand on the slider. The service takes a level that it did not write and that
//! holds still for the wish of the user, and bends its curve through it. So nothing here talks to the service.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use bunt_i18n::Translations;
use gtk4::{self as gtk, gio, glib, prelude::*};

/// 밝기 막대가 밖에서 바뀐 밝기(자동 밝기, 단축키, 시스템 설정)를 읽는 간격
const POLL: Duration = Duration::from_millis(100);
/// 사람이 막대를 움직인 뒤 이만큼은 밖의 값으로 막대를 옮기지 않는다(끄는 동안 막대가 손가락과 다투지 않게)
const HOLD: Duration = Duration::from_millis(500);

/// The brightness keys cut the range into as many steps as the volume keys
const KEY_STEPS: f64 = 16.0;
/// The darkest level of the slider and the keys. 0 turns the light off, and then nobody finds the way back
const DARKEST: f64 = 0.01;
/// After this long a key looks if its level is still there
const CHECK: Duration = Duration::from_millis(60);

/// The level after one press of a brightness key. Between two steps, it moves from the nearest one
fn stepped(level: f64, up: bool) -> f64 {
    let step = (level * KEY_STEPS).round() + if up { 1.0 } else { -1.0 };
    (step / KEY_STEPS).clamp(DARKEST, 1.0)
}

/// 내장 화면의 밝기 (/sys/class/backlight). 바꾸기는 logind가 한다
#[derive(Clone)]
pub struct Backlight {
    name: String,
    max: u32,
}

impl Backlight {
    pub fn find() -> Option<Self> {
        let entry = std::fs::read_dir("/sys/class/backlight")
            .ok()?
            .flatten()
            .next()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let max = read_number(entry.path().join("max_brightness"))?;
        (max > 0).then_some(Self { name, max })
    }

    fn read(&self, file: &str) -> Option<u32> {
        read_number(
            Path::new("/sys/class/backlight")
                .join(&self.name)
                .join(file),
        )
    }

    fn get(&self) -> f64 {
        f64::from(self.read("brightness").unwrap_or(self.max)) / f64::from(self.max)
    }

    /// The panel is on and lit. It is not at a closed lid, and while the compositor keeps it dark for music
    fn lit(&self) -> bool {
        self.read("brightness") != Some(0) && self.read("bl_power").unwrap_or(0) == 0
    }

    fn raw(&self, fraction: f64) -> u32 {
        (fraction.clamp(DARKEST, 1.0) * f64::from(self.max)).round() as u32
    }

    fn set(&self, fraction: f64) {
        let value = self.raw(fraction);
        let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
            return;
        };
        bus.call(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/session/auto",
            "org.freedesktop.login1.Session",
            "SetBrightness",
            Some(&("backlight", self.name.as_str(), value).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            |result| {
                if let Err(err) = result {
                    eprintln!("bunt-shell: SetBrightness: {err}");
                }
            },
        );
    }

    /// 밝기 막대: 해 아이콘과 막대
    pub fn slider(self, tr: &Translations) -> gtk::Box {
        self.bar(tr).row
    }

    /// The same slider, for the brightness keys
    pub fn bar(self, tr: &Translations) -> Bar {
        let scale = gtk::Scale::builder()
            .orientation(gtk::Orientation::Horizontal)
            .adjustment(&gtk::Adjustment::new(self.get(), 0.0, 1.0, 0.01, 0.1, 0.0))
            .hexpand(true)
            .build();
        scale.update_property(&[gtk::accessible::Property::Label(&tr.get("cc-brightness"))]);
        let touched = Rc::new(Cell::new(None::<Instant>));
        let setter = self.clone();
        let user = touched.clone();
        let handler = Rc::new(scale.connect_value_changed(move |scale| {
            user.set(Some(Instant::now()));
            setter.set(scale.value());
        }));
        self.clone()
            .follow(&scale, handler.clone(), touched.clone());
        let slider = gtk::Box::builder()
            .spacing(6)
            .css_classes(["slider-row"])
            .build();
        slider.append(&gtk::Image::from_icon_name("display-brightness-symbolic"));
        slider.append(&scale);
        Bar {
            row: slider,
            scale,
            backlight: self,
            handler,
            touched,
        }
    }

    /// 패널이 열려 있는 동안 밝기 막대가 밖에서 바뀐 밝기를 따라간다. 자동 밝기(buntos-auto-brightness)가 천천히
    /// 바꾸는 것도 보인다. 막대를 옮길 때는 값을 다시 쓰지 않게 막대의 신호를 막고, 사람이 방금 움직였으면 기다린다.
    /// 막대가 보이지 않으면 멈춘다
    fn follow(
        self,
        scale: &gtk::Scale,
        handler: Rc<glib::SignalHandlerId>,
        touched: Rc<Cell<Option<Instant>>>,
    ) {
        // The bar of the brightness keys lives as long as the shell: no timer while nobody sees it
        let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
        let running = timer.clone();
        scale.connect_unmap(move |_| {
            if let Some(timer) = running.take() {
                timer.remove();
            }
        });
        scale.connect_map(move |scale| {
            let (weak, backlight) = (scale.downgrade(), self.clone());
            let (handler, touched) = (handler.clone(), touched.clone());
            let source = glib::timeout_add_local(POLL, move || {
                let Some(scale) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if touched.get().is_some_and(|at| at.elapsed() < HOLD) {
                    return glib::ControlFlow::Continue;
                }
                let now = backlight.get();
                let step = 1.0 / f64::from(backlight.max);
                if (scale.value() - now).abs() > step * 1.5 {
                    scale.block_signal(&handler);
                    scale.set_value(now);
                    scale.unblock_signal(&handler);
                }
                glib::ControlFlow::Continue
            });
            if let Some(old) = timer.replace(Some(source)) {
                old.remove();
            }
        });
    }
}

/// The slider that the brightness keys move
pub struct Bar {
    row: gtk::Box,
    scale: gtk::Scale,
    backlight: Backlight,
    handler: Rc<glib::SignalHandlerId>,
    touched: Rc<Cell<Option<Instant>>>,
}

impl Bar {
    pub fn row(&self) -> &gtk::Box {
        &self.row
    }

    /// One press of a brightness key. False if the screen is off or dark: then the key does nothing
    pub fn step(&self, up: bool) -> bool {
        if !self.backlight.lit() {
            return false;
        }
        // logind can still be busy with the last press of a held key: the slider already has that level
        let recent = self.touched.get().is_some_and(|at| at.elapsed() < HOLD);
        let level = if recent {
            self.scale.value()
        } else {
            self.backlight.get()
        };
        let next = stepped(level, up);
        self.scale.block_signal(&self.handler);
        self.scale.set_value(next);
        self.scale.unblock_signal(&self.handler);
        let pressed = Instant::now();
        self.touched.set(Some(pressed));
        self.backlight.set(next);
        self.check(next, pressed);
        true
    }

    /// Automatic brightness writes 60 times a second in a fade. A write that was on its way at the press can
    /// land after it. The service then sees its own level and goes on, and the press is lost. So write again
    fn check(&self, level: f64, pressed: Instant) {
        let (backlight, touched) = (self.backlight.clone(), self.touched.clone());
        glib::timeout_add_local_once(CHECK, move || {
            let last = touched.get() == Some(pressed);
            if last && backlight.lit() && backlight.read("brightness") != Some(backlight.raw(level))
            {
                backlight.set(level);
            }
        });
    }
}

fn read_number(path: PathBuf) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// 자동 밝기의 사용자 서비스와 조도 센서. 시스템 설정의 디스플레이 페이지(settings/src/pages/display.rs)와 같다
const AUTO_UNIT: &str = "buntos-auto-brightness.service";
const LIGHT_SENSOR: &str = "tb375fc-als";

/// 이 기기에 자동 밝기가 있는지: 서비스와 조도 센서가 둘 다 있을 때
pub fn auto_available() -> bool {
    Path::new("/usr/lib/systemd/user").join(AUTO_UNIT).exists()
        && std::fs::read_dir("/sys/bus/iio/devices").is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                std::fs::read_to_string(entry.path().join("name"))
                    .is_ok_and(|name| name.trim() == LIGHT_SENSOR)
            })
        })
}

/// 켜져 있다는 표시이자 사용자가 맞춘 밝기 보정값(서비스가 쓴다)
fn auto_config() -> PathBuf {
    glib::user_config_dir()
        .join("buntos")
        .join("auto-brightness")
}

pub fn auto_enabled() -> bool {
    auto_config().exists()
}

pub fn set_auto(on: bool) {
    let config = auto_config();
    if !on {
        let _ = std::fs::remove_file(&config);
    } else if !config.exists() {
        if let Some(dir) = config.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&config, "0\n");
    }
    // enable이라야 다음 로그인에도 뜬다. 끄면 표시 파일이 없어 ConditionPathExists로도 뜨지 않는다
    let verb = if on { "enable" } else { "disable" };
    let argv = ["systemctl", "--user", verb, "--now", AUTO_UNIT].map(std::ffi::OsStr::new);
    if let Err(err) = gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE) {
        eprintln!("bunt-shell: auto-brightness {verb}: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brightness_keys_move_by_a_sixteenth_and_never_to_dark() {
        assert_eq!(stepped(0.5, true), 0.5625);
        assert_eq!(stepped(0.5, false), 0.4375);
        // Automatic brightness stops between the steps
        assert_eq!(stepped(0.41, true), 0.5);
        assert_eq!(stepped(0.41, false), 0.375);
        assert_eq!(stepped(1.0, true), 1.0);
        assert_eq!(stepped(0.0625, false), DARKEST);
        assert_eq!(stepped(DARKEST, false), DARKEST);
        assert_eq!(stepped(DARKEST, true), 0.0625);
    }

    #[test]
    fn numbers_are_read_from_sysfs_files() {
        let dir = std::env::temp_dir().join(format!("bunt-shell-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("max_brightness");
        std::fs::write(&file, "937\n").unwrap();
        assert_eq!(read_number(file), Some(937));
        assert_eq!(read_number(dir.join("missing")), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
