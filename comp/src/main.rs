// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! bunt-comp: buntOS Wayland 컴포지터 (Smithay 기반, ARCHITECTURE D4)

mod agent;
// 사람과 AI가 함께 쓸 때 사람을 먼저 두는 규칙, AI 멈춤과 활동
mod agent_guard;
// AI 대상 강조 테두리
mod agent_target;
mod agent_terminal;
// The built-in screen turns with the device (iio-sensor-proxy)
mod appmenu;
mod auto_rotate;
mod background_effect;
mod blur;
mod caps_lock;
mod charge_view;
mod clipboard;
mod config;
mod cursor;
mod dbus;
mod dmabuf;
/// 앱의 끌어 놓기 아이콘
mod dnd;
// 프레임이 떨어지면 GPU의 최소 클럭을 올린다
mod frame_floor;
mod gestures;
mod gpu;
mod grabs;
// 컴포지터끼리 화면을 끄지 않고 넘겨주고 넘겨받기
mod handover;
// 쓰지 않을 때 화면 끄기와 배터리일 때 자동 잠자기
mod idle;
mod ime;
mod input;
mod keyboard_kind;
mod layout;
mod libinput_source;
mod lid;
mod panels;
// 펜: 태블릿 프로토콜(zwp_tablet_v2)과, 그것을 모르는 앱에 포인터로 보내기
mod pen;
// 시스템 설정의 연결된 마우스: 물리 장치마다 한 줄
mod pointer_list;
mod power_saver;
mod prefs;
mod render;
mod screenshot;
mod shmdiff;
mod shortcuts;
#[cfg(test)]
mod spare_buffer;
// How the workspaces and the overview get to their place
mod spring;
mod state;
#[cfg(test)]
mod testing;
mod texture_shader;
mod toplevels;
mod udev;
mod window_edges;
mod windows;
mod workspaces;
// 세션: 화면 잠금, 로그아웃, 강제 종료, logind
mod logind;
mod media;
mod session;
mod session_lock;
// ⇧⌘5의 고칠 수 있는 선택 영역과 화면 기록, 창 최소화 효과
mod minimize;
mod mirror;
mod recording;
mod selection;
// 터치 화면: 손가락마다의 포커스, 손가락의 창 끌기, 가장자리 스와이프
mod touch;
// 입력 장치로 정하는 포인터 모드와 터치 모드
mod input_mode;
// 셸의 화면 키보드: 셸에만 알리는 글 입력 상태, 셸이 누른 키, 키보드 위까지의 창 자리
mod night_light;
mod osk;
// The overview of all windows, and how it looks
mod overview;
mod overview_scene;
// 입력기의 후보를 화면 키보드 윗줄로 넘기기
mod candidates;

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let config = config::Config::load();
    if let Err(err) = udev::run(config) {
        tracing::error!("bunt-comp failed: {err}");
        std::process::exit(1);
    }
}
