// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 깨어 있기. 켜 두면 저절로 화면이 꺼지거나 잠들지 않고 전원 버튼은 화면만 끈다. 상태는 컴포지터 하나에
//! 있고(GetStayAwake, SetStayAwake) 제어 센터의 단추, 메뉴 막대의 잔, 시스템 설정의 배터리가 같은 스위치다.
//! 켜 둔 채 잊으면 배터리가 닳으므로 켜진 동안 메뉴 막대에 잔 아이콘이 보인다.

use std::rc::Rc;

use bunt_i18n::Translations;
use gtk4::{self as gtk, prelude::*};

use crate::{
    control_center::Services,
    extras::{self, Menu},
    menubar::open_settings,
};

/// 켬: 김이 나는 잔. 끔: 빈 잔
pub const ON_ICON: &str = "org.buntos.StayAwake-symbolic";
pub const OFF_ICON: &str = "org.buntos.StayAwakeOff-symbolic";

/// 깨어 있기를 켜 둔 동안만 보이는 잔 아이콘. 누르면 끌 수 있다. The menu also has the choice whether it turns off when the
/// power is unplugged, as System Settings > Battery
pub fn extra(tr: &Rc<Translations>, services: &Services) -> gtk::MenuButton {
    let stay_awake = &services.stay_awake;
    let image = gtk::Image::from_icon_name(ON_ICON);
    let menu = Menu::new();
    let button = extras::button(&image, &menu, &tr.get("cc-stay-awake"));
    let weak = button.downgrade();
    stay_awake.subscribe(move |stay_awake| {
        if let Some(button) = weak.upgrade() {
            button.set_visible(stay_awake.current() == Some(true));
        }
    });
    let (tr, stay_awake) = (tr.clone(), stay_awake.clone());
    let unplugged = services.stay_awake_ends_unplugged.clone();
    menu.on_show(move |menu| {
        let setter = stay_awake.clone();
        menu.title_switch(
            &tr.get("cc-stay-awake"),
            stay_awake.current() == Some(true),
            move |on| setter.set(on),
        );
        // An older compositor does not have it
        if let Some(on) = unplugged.current() {
            let setter = unplugged.clone();
            menu.switch(&tr.get("stay-awake-unplugged"), on, move |on| {
                setter.set(on)
            });
        }
        menu.separator();
        menu.action(&tr.get("power-settings"), || open_settings(Some("battery")));
    });
    button
}
