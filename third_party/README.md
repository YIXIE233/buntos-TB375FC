<!-- SPDX-FileCopyrightText: 2026 buntOS contributors -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# 고쳐 쓰는 외부 코드

업스트림에 아직 고침이 없는 외부 크레이트를 고쳐 쓴다. 작업 공간의 `Cargo.toml`이 `[patch.crates-io]`로 이 사본을 쓰게 한다. 업스트림이 고치면 사본과 패치 항목을 지운다.

커널에 넣는 외부 드라이버(EVDI)는 사본을 두지 않는다. 커널 빌드가 판을 고정해 받고, 고침은 `kernel/tb375fc/evdi/`에 둔다(맨 아래 절).

## smithay 0.7.0

- 사본: `smithay/`는 crates.io의 smithay 0.7.0 그대로다(업스트림 커밋 a166cf4c94b5, `smithay/.cargo_vcs_info.json`). 레지스트리 표시 파일 `.cargo-ok`는 뺐고, 저장소의 무시 규칙에 걸리는 `Cargo.toml.orig`(`*.orig`)와 `Cargo.lock`(smithay의 `.gitignore`)은 커밋되지 않는다. 둘 다 빌드에 쓰이지 않는다. 라이선스는 MIT(`smithay/LICENSE.txt`)다.
- 고침: `smithay-layer-ceil.patch`, `smithay-drm-damage-transform.patch`, `smithay-tablet-removed.patch`, `smithay-fence-shared-only.patch`, `smithay-one-flip-per-change.patch`, `smithay-keep-buffers.patch` 여섯이다. 고칠 때는 사본에 바로 고치고 패치를 다시 만든다(레지스트리의 원본과 `diff -u`). 업스트림에서 가져온 고침은 업스트림 커밋의 패치 그대로 둔다.
- 까닭: layer-shell 표면을 놓는 `LayerMap`은 출력의 논리 크기를 반올림하고, 창을 놓는 `Space::output_geometry`는 올림한다. 물리 너비를 배율로 나눈 값이 정수가 아니면 layer 표면이 마지막 물리 픽셀 한 줄을 덮지 못한다. 업스트림 이슈 [Smithay/smithay#1650](https://github.com/Smithay/smithay/issues/1650)(2025-01-27, 고침 없음)과 같다.
  - 2026-11-30 TB375FC(2944×1840, 225%): 2944 ÷ 2.25 = 1308.4다. 배경화면과 메뉴 막대가 논리 1308(물리 2943)로 놓여, 오른쪽 끝 한 줄에 컴포지터의 그라데이션(위쪽이 파랑)이 보였다. 최대화한 창은 1309로 놓여 덮었다. 시험 VM(2944×1840, 225%, 그림 배경화면)에서 같게 재현했다.
- 고친 뒤: `LayerMap`도 올림해 1309로 놓는다. 출력 밖으로 넘치는 1.25 물리 픽셀(1309 × 2.25 = 2945.25)은 잘려 보이지 않는다.
- 업그레이드: smithay를 올릴 때 업스트림이 #1650을 고쳤으면 이 사본과 패치 항목을 지운다. 아니면 새 판에 패치를 다시 얹는다.

### 돌린 화면의 FB_DAMAGE_CLIPS (`smithay-drm-damage-transform.patch`)

- 업스트림 커밋 [298ebc9](https://github.com/Smithay/smithay/commit/298ebc9aafd3894e1ff819af224da4902d5a6e0c)(2026-06-01, [Smithay/smithay#1651](https://github.com/Smithay/smithay/issues/1651)의 고침)을 0.7.0에 그대로 얹었다. 0.7.0 뒤에 들어가 아직 crates.io 판에 없다.
- 까닭: `DrmCompositor`가 평면의 `FB_DAMAGE_CLIPS`에 렌더 손상을 출력 회전 그대로 넘겼다. 이 속성은 프레임버퍼 좌표여야 한다. 손상 영역만 다시 읽는 드라이버에서는 돌린 화면의 일부만 바뀐다.
  - 2026-12-09 TB375FC: DisplayLink 독(EVDI)의 세로 모니터를 270°로 돌리자 화면의 아래 일부만 새로 그려지고 나머지는 돌리기 전 화면이 남았다. 프레임버퍼는 다 돌아가 있었다(직접 읽어 확인). EVDI와 DisplayLinkManager는 손상 영역만 USB로 보낸다.
- 업그레이드: smithay를 0.7.0보다 새 판으로 올리면 이 고침이 들어 있으므로 패치 항목을 지운다.

### 펜이 빠졌다고 알리기 (`smithay-tablet-removed.patch`)

- 까닭: `TabletSeatHandle::remove_tablet`은 앱에 `zwp_tablet_v2.removed`를 보내지 않는다. `remove_tool`은 핸들이 없어질 때(`Drop`) 보내려 하지만, 앱마다의 객체가 핸들의 사본을 쥐고 있어 그때가 오지 않는다. 가상 터미널을 오가면 장치가 빠졌다 다시 붙으므로, 앱에 없는 펜이 쌓인다.
- 고친 뒤: 뺄 때 모든 앱에 `removed`를 보낸다. 앱이 펜을 받을 수 있는지 묻는 `TabletToolHandle::accepted_by`도 더했다. 받지 못하는 앱에는 컴포지터가 포인터로 보낸다(`comp/src/pen.rs`).
- 업그레이드: 0.7.0 뒤의 업스트림은 이 모듈을 새로 썼고 `removed`를 보낸다. smithay를 올리면 이 고침을 지우고 `pen.rs`를 새 API에 맞춘다.

### 컨텍스트를 나눌 때만 펜스 두기 (`smithay-fence-shared-only.patch`)

- 까닭: `GlesRenderer`는 텍스처를 하나 그릴 때마다 `glFenceSync`를 부르고 앞의 펜스를 기다린다. 펜스는 다른 EGL 컨텍스트가 같은 텍스처를 쓸 때만 필요하다. 한 컨텍스트의 명령은 차례대로 실행된다. 타일 방식 GPU(panfrost)에서는 펜스마다 그리던 일을 커널에 제출하므로, 창이 많으면 프레임 시간의 많은 부분이 된다.
  - 2026-12-23 TB375FC: 앱을 스크롤할 때 컴포지터 CPU 시간의 39%가 `update_read`였다.
- 고친 뒤: `EGLContext::is_shared()`일 때만 펜스를 둔다. 컴포지터는 컨텍스트를 하나만 만든다. 나누는 컨텍스트에서는 전과 같다.
- 업그레이드: smithay를 올릴 때 업스트림의 `gles/mod.rs`가 펜스를 늘 두는지 보고, 그렇다면 다시 얹는다.

### 바뀐 그림은 한 번만 내기 (`smithay-one-flip-per-change.patch`)

- 까닭: 바뀐 것이 없어도 `OutputDamageTracker`는 나이가 2 이상인 버퍼에 지난 프레임의 손상을 다시 그린다. `DrmCompositor`는 그것을 새 프레임으로 보고, 화면에 있는 것과 같은 그림을 다른 버퍼로 한 번 더 낸다. 고정 주사율에서는 보이지 않지만, 가변 주사율에서는 그림 하나에 화면이 두 번 갱신된다.
  - 2026-12-28 TB375FC: 초당 30번 바뀌는 창에서 화면이 60번 갱신되고, 간격이 8ms와 25ms로 번갈았다.
- 고친 뒤: `DrmCompositor`는 마지막에 그린 버퍼가 화면에 떠 있으면(`Swapchain::is_latest`) `render_output_if_changed`로 그린다. 새 손상이 없으면 그리지도 내지도 않는다. 오래된 버퍼는 다음에 바뀔 때 함께 고친다. 직접 스캔아웃 뒤, 전체 갱신, 나이 0에서는 전과 같다. 다른 곳이 쓰는 `render_output`도 그대로다.
- 플립이 실패하거나 그린 프레임을 내지 않고 버리면 버퍼 나이를 모두 0으로 돌려 다음에 전체를 그린다. 전에는 두 번째 그리기가 잃은 그림을 메울 때가 있었다.
- 세션 잠금은 낸 프레임만 센다. 그래서 잠금이 기다리는 첫 프레임은 `comp/src/udev.rs`가 버퍼 나이를 0으로 돌려 꼭 내게 한다(`SessionLock::needs_frame`).
- 시험: `comp/src/spare_buffer.rs`.
- 업그레이드: 2026-12-28의 smithay master도 같다. 시험의 마지막 확인(고치기 전의 길은 두 번 낸다)이 깨지면 업스트림이 고친 것이므로 이 패치를 지운다.

### Keep the screen buffers (`smithay-keep-buffers.patch`)

- Why: `Swapchain::reset_buffer_ages` dropped a buffer that was in use, and `acquire` took the first free slot even if it was empty and a free buffer was next to it. Each lock of the screen so needed a new buffer. On the TB375FC that is 21 MB in one piece from the CMA area, and it can fail for minutes while the memory is busy: the screen stayed black (2027-01-01).
- Now: a reset only sets the ages to 0, and `acquire` allocates only if no buffer is free.
- It goes on top of `smithay-one-flip-per-change.patch`.
- Test: `the_screen_goes_on_with_its_buffers_when_the_memory_is_full` in `comp/src/spare_buffer.rs`.

## EVDI (DisplayLink 화면의 커널 모듈)

- 원천: [DisplayLink/evdi](https://github.com/DisplayLink/evdi)의 커밋 `bd30781`(v1.15.1 뒤 13개, 2026-11-23)이다. `kernel/tb375fc/build.sh prepare`가 GitHub의 그 커밋 tarball을 받아 sha256으로 확인하고(`evdi_commit`, `evdi_sha256`), `module/`을 커널 작업 트리의 `drivers/gpu/drm/evdi`에 넣는다. 저장소에는 사본을 두지 않는다.
  - v1.15.1 태그가 아니라 이 커밋인 까닭: 기기에서 DisplayLink 6.3과 같이 시험한 것이 이 커밋이고, 태그 뒤에 USB 독을 뽑을 때의 고침(`USB_DEVICE_REMOVE`를 받아 장치 없애기, 부모 장치가 없을 때의 검사)과 Linux 7.4 빌드 고침이 들어 있다.
- 고침: `kernel/tb375fc/evdi/evdi-map-gem-pages-cached-outside-x86.patch` 하나다. ARM에서 DisplayLink 화면에 옛 픽셀이 줄무늬로 남던 것을 고친다(사용자 매핑은 쓰기 결합인데 커널은 캐시 매핑으로 읽고, 캐시는 x86에서만 비운다. 체크리스트 6.7 5b). 업스트림에 낼 후보다.
- 빌드: `kernel/tb375fc/evdi/Kbuild`가 upstream `module/Makefile` 대신 트리 안 빌드를 맡고, `evdi/linux-drm-build-evdi.patch`가 DRM의 Kconfig·Makefile에 넣는다. 설정은 `DRM_EVDI=m`(보드 조각)이다. 그래서 개발 커널과 이미지용 커널 꾸러미(`linux-image-<판>`)에 다른 모듈과 같은 판, 서명, 압축으로 들어간다. 트리 밖에서 따로 만들어 꾸러미 하나를 더 두는 길은 서명 키(이미지 빌드가 끝나면 출력과 함께 지운다), mkosi 목록, depmod를 따로 챙겨야 해서 쓰지 않는다.
- 라이선스: 커널 모듈은 GPL-2.0-only(`module/LICENSE`, 파일 머리. 사용자 공간과 나누는 헤더 `evdi_drm.h`만 GPL-2.0 WITH Linux-syscall-note)라 커널과 같이 넣는다. 사용자 공간 라이브러리 libevdi는 LGPL-2.1-or-later다. DisplayLinkManager(Synaptics, 독점, 약관)는 넣지 않는다. 그것과 함께 오는 libevdi, `displaylink-driver.service`, udev 규칙은 사용자가 기기에 따로 설치한다. EVDI 모듈은 DisplayLinkManager가 `modprobe evdi`로 올리므로, 그것을 깔지 않은 기기에서는 쓰이지 않는다.
- 업그레이드: 새 커밋으로 올릴 때는 `evdi_commit`과 `evdi_sha256`을 바꾸고, 고침이 그대로 얹히는지와 `module/Makefile`의 목적 파일 목록이 `Kbuild`와 같은지 본다. 업스트림이 캐시 고침을 받으면 패치를 지운다.
