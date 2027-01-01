// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 음량 키의 표시 (macOS 26). 키를 누르면 메뉴 막대 아래 오른쪽에 작은 음량 막대를
//! 잠깐 띄운다. 키는 컴포지터가 받아 ShortcutActivated로 알린다. 막대를 끌어도
//! 음량이 바뀌고, 포인터가 위에 있는 동안은 닫지 않는다. 출력 장치가 없으면 뜨지 않는다.
//!
//! The brightness keys use the same panel with the brightness bar, and the microphone key with a line of text: only one
//! of them shows at a time.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use bunt_i18n::Translations;
use gtk4::{self as gtk, glib, prelude::*};
use gtk4_layer_shell::{Edge, Layer, LayerShell};

use crate::{
    backlight::{Backlight, Bar},
    clip_input_to_child, layer_window,
    sound::{self, Sound},
};

/// 마지막 키 뒤로 보이는 시간
const SHOWN: Duration = Duration::from_millis(1500);
/// 사라지는 시간 (style.css의 --duration)
const FADE: Duration = Duration::from_millis(200);
const WIDTH: i32 = 240;

/// What the microphone key shows
struct Microphone {
    row: gtk::Box,
    icon: gtk::Image,
    label: gtk::Label,
    on: String,
    off: String,
}

impl Microphone {
    fn new(tr: &Translations) -> Self {
        let icon = gtk::Image::new();
        let label = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        let row = gtk::Box::builder()
            .spacing(6)
            .visible(false)
            .css_classes(["slider-row", "microphone-row"])
            .build();
        row.append(&icon);
        row.append(&label);
        Self {
            row,
            icon,
            label,
            on: tr.get("sound-microphone-on"),
            off: tr.get("sound-microphone-off"),
        }
    }

    fn set(&self, muted: bool) {
        let (icon, text) = if muted {
            ("microphone-sensitivity-muted-symbolic", &self.off)
        } else {
            ("audio-input-microphone-symbolic", &self.on)
        };
        self.icon.set_icon_name(Some(icon));
        self.label.set_label(text);
    }
}

/// The part of the panel that shows
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Volume,
    Brightness,
    Microphone,
}

/// 복제해도 같은 표시를 가리킨다
#[derive(Clone)]
pub struct VolumeHud(Rc<Inner>);

struct Inner {
    window: gtk::ApplicationWindow,
    panel: gtk::Box,
    sound: Sound,
    volume_bar: gtk::Box,
    /// None without a built-in screen
    brightness: Option<Bar>,
    microphone: Microphone,
    timer: RefCell<Option<glib::SourceId>>,
    hovered: Cell<bool>,
}

impl VolumeHud {
    pub fn start(app: &gtk::Application, tr: &Translations, sound: &Sound) -> Self {
        let window = layer_window(app, "bunt-volume-hud");
        window.set_layer(Layer::Overlay);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Right, true);
        window.set_resizable(false);
        clip_input_to_child(&window);
        let panel = gtk::Box::builder()
            .width_request(WIDTH)
            .css_classes(["volume-hud"])
            .build();
        let volume_bar = sound::slider(tr, sound);
        panel.append(&volume_bar);
        let brightness = Backlight::find().map(|backlight| backlight.bar(tr));
        if let Some(bar) = &brightness {
            bar.row().set_visible(false);
            panel.append(bar.row());
        }
        let microphone = Microphone::new(tr);
        panel.append(&microphone.row);
        window.set_child(Some(&panel));
        let hud = Self(Rc::new(Inner {
            window,
            panel,
            sound: sound.clone(),
            volume_bar,
            brightness,
            microphone,
            timer: RefCell::default(),
            hovered: Cell::new(false),
        }));
        let motion = gtk::EventControllerMotion::new();
        let (entered, left) = (hud.clone(), hud.clone());
        motion.connect_enter(move |_, _, _| {
            entered.0.hovered.set(true);
            entered.stop_timer();
        });
        motion.connect_leave(move |_| {
            left.0.hovered.set(false);
            left.start_timer();
        });
        hud.0.panel.add_controller(motion);
        hud
    }

    pub fn window(&self) -> &gtk::ApplicationWindow {
        &self.0.window
    }

    pub fn step(&self, up: bool) {
        self.0.sound.step(up);
        self.show_volume();
    }

    pub fn toggle_mute(&self) {
        self.0.sound.toggle_mute();
        self.show_volume();
    }

    pub fn step_brightness(&self, up: bool) {
        if let Some(bar) = &self.0.brightness
            && bar.step(up)
        {
            self.show(Part::Brightness);
        }
    }

    fn show_volume(&self) {
        if self.0.sound.volume().is_some() {
            self.show(Part::Volume);
        }
    }

    pub fn toggle_microphone(&self) {
        let hud = self.clone();
        glib::spawn_future_local(async move {
            if let Some(muted) = hud.0.sound.toggle_microphone().await {
                hud.0.microphone.set(muted);
                hud.show(Part::Microphone);
            }
        });
    }

    fn show(&self, part: Part) {
        self.0.volume_bar.set_visible(part == Part::Volume);
        self.0.microphone.row.set_visible(part == Part::Microphone);
        if let Some(bar) = &self.0.brightness {
            bar.row().set_visible(part == Part::Brightness);
        }
        // 떠 있는 창을 다시 띄우면 그때마다 배치를 새로 해서 막대가 끊긴다
        if !self.0.window.is_visible() {
            self.0.window.set_visible(true);
            self.0.window.present();
        }
        // 첫 그림 뒤에 켜야 나타나는 전환이 돈다
        let panel = self.0.panel.clone();
        glib::idle_add_local_once(move || panel.add_css_class("shown"));
        self.start_timer();
    }

    fn stop_timer(&self) {
        if let Some(timer) = self.0.timer.take() {
            timer.remove();
        }
    }

    fn start_timer(&self) {
        self.stop_timer();
        if self.0.hovered.get() {
            return;
        }
        let hud = self.clone();
        let timer = glib::timeout_add_local_once(SHOWN, move || {
            hud.0.timer.take();
            hud.0.panel.remove_css_class("shown");
            let faded = hud.clone();
            let timer = glib::timeout_add_local_once(FADE, move || {
                faded.0.timer.take();
                faded.0.window.set_visible(false);
            });
            hud.0.timer.replace(Some(timer));
        });
        self.0.timer.replace(Some(timer));
    }
}
