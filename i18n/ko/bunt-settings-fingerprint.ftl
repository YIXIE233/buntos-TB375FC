# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Fingerprints in Users & Groups (settings/src/pages/fingerprint.rs)
fingerprint-heading = 지문
fingerprint-heading-other = { $name }의 지문
fingerprint-footnote = 지문 판독기에 손가락을 대면 로그인하고 화면 잠금을 풉니다. 지문은 판독기 안에만 있고 어떤 프로그램도 읽을 수 없습니다. 암호도 언제나 쓸 수 있습니다.
fingerprint-footnote-other = 등록한 손가락으로 { $name } 계정에 로그인하고 화면 잠금을 풉니다.
fingerprint-none = 등록한 지문 없음
fingerprint-none-text = 손가락을 대어 로그인하고 화면 잠금을 풉니다.
fingerprint-none-text-other = { $name } 계정은 암호로 로그인합니다.
fingerprint-finger = 손가락 { $number }
fingerprint-add-row = 다른 손가락
fingerprint-add-text = 사용자마다 { $max }개까지 등록할 수 있습니다.
fingerprint-max = { $max }개를 모두 등록했습니다. 더 등록하려면 하나를 지우십시오.
fingerprint-add = 추가…
fingerprint-remove = 지우기
fingerprint-remove-named = { $name } 지우기
fingerprint-rename = { $name } 바꾸기
fingerprint-rename-title = 어느 손가락입니까?
fingerprint-name = 손가락
# The list of fingers. The service keeps the part after "fingerprint-"
fingerprint-right-thumb = 오른손 엄지
fingerprint-right-index = 오른손 검지
fingerprint-right-middle = 오른손 중지
fingerprint-right-ring = 오른손 약지
fingerprint-right-little = 오른손 소지
fingerprint-left-thumb = 왼손 엄지
fingerprint-left-index = 왼손 검지
fingerprint-left-middle = 왼손 중지
fingerprint-left-ring = 왼손 약지
fingerprint-left-little = 왼손 소지
fingerprint-save = 저장
fingerprint-keyring = 로그인할 때 저장된 암호 열기
fingerprint-keyring-text = 로그인 화면에서 손가락을 대면 앱이 저장한 암호도 함께 엽니다.
fingerprint-keyring-again = 이 기기에 손가락을 새로 등록해 꺼졌습니다. 다시 켜십시오.
fingerprint-keyring-renew = 다음에 암호로 로그인하면 다시 작동합니다.

fingerprint-cancel = 취소
fingerprint-continue = 계속
fingerprint-done = 완료
fingerprint-again = 다시 시도
fingerprint-later = 나중에 하기
fingerprint-password = 암호
fingerprint-password-needed = 계속하려면 로그인 암호를 입력하십시오.
fingerprint-password-other = 계속하려면 { $name }의 암호가 아니라 사용자 본인의 로그인 암호를 입력하십시오.
fingerprint-finger-needed = 이미 등록한 손가락을 지문 판독기에 대거나 로그인 암호를 입력하십시오.
fingerprint-finger-other = { $name }의 것이 아니라 사용자 본인의 손가락을 지문 판독기에 대거나 본인의 로그인 암호를 입력하십시오.
fingerprint-password-wrong = 암호가 틀렸습니다.
fingerprint-wait = 암호가 여러 번 틀렸습니다. { $minutes }분 뒤에 다시 시도하십시오.
fingerprint-busy = 지문 판독기를 다른 곳에서 쓰고 있습니다. 잠시 뒤 다시 시도하십시오.
fingerprint-cancelled = 화면이 잠겼거나 기기가 잠자기에 들어가 멈췄습니다. 등록한 손가락은 없습니다.
fingerprint-full = 이 사용자는 손가락을 모두 등록했습니다. 먼저 하나를 지우십시오.
fingerprint-no-space = 지문 판독기에 자리가 없습니다. 먼저 손가락 하나를 지우십시오.
fingerprint-timeout = 1분 동안 손가락이 닿지 않았습니다.
fingerprint-denied = 이 지문을 바꿀 권한이 없습니다.
fingerprint-failed = 지문 판독기가 응답하지 않습니다. 잠시 뒤 다시 시도하십시오.

fingerprint-add-title = 지문 추가
fingerprint-add-title-other = { $name }의 지문 추가
fingerprint-scan-start = 지문 판독기에 손가락을 대십시오
fingerprint-scan-start-sub = 그림이 바뀌면 손가락을 떼십시오.
fingerprint-scan-new = 이제 새 손가락을 지문 판독기에 대십시오
fingerprint-scan-again = 손가락을 뗐다가 다시 대십시오
fingerprint-scan-left = { $count ->
    [0] 거의 끝났습니다
   *[other] { $count }번 더
}
fingerprint-hint-partial = 센서를 더 넓게 덮으십시오.
fingerprint-hint-unclear = 뚜렷하지 않습니다. 손가락을 조금 더 오래 대십시오.
fingerprint-hint-dirty = 센서를 닦고 다시 대십시오.
fingerprint-hint-slow = 손가락을 움직이지 마십시오.
fingerprint-hint-fast = 너무 빠릅니다. 손가락을 조금 더 오래 대십시오.
fingerprint-added = 지문을 추가했습니다
fingerprint-added-text = 이제 이 손가락으로 로그인하고 화면 잠금을 풀 수 있습니다.
fingerprint-added-other = 암호로 처음 로그인한 다음부터 이 손가락을 쓸 수 있습니다.
fingerprint-failed-title = 바뀐 것이 없습니다
fingerprint-remove-title = 이 지문을 지우겠습니까?
fingerprint-remove-text = “{ $name }”(으)로 더는 로그인하거나 화면 잠금을 풀 수 없습니다.
fingerprint-removed = 지문을 지웠습니다

fingerprint-keyring-title = 로그인할 때 저장된 암호 열기
fingerprint-keyring-intro = 로그인 암호를 이 기기의 보안 영역에 봉인하고 손가락으로만 엽니다. 계속하려면 암호를 입력하십시오.
fingerprint-keyring-touch1 = 지문 판독기에 손가락을 대십시오
fingerprint-keyring-touch1-sub = 두 번 대면 로그인할 때 저장된 암호도 열 수 있습니다.
fingerprint-keyring-touch2 = 시험 삼아 한 번 더 대십시오
fingerprint-keyring-touch2-sub = 먼저 손가락을 떼십시오.
fingerprint-keyring-done = 로그인할 때 저장된 암호를 엽니다
fingerprint-keyring-done-text = 다음 로그인부터 한 번만 대면 됩니다.
fingerprint-no-match = 인식하지 못했습니다. 손가락을 뗐다가 다시 대십시오.

fingerprint-first-run-title = 손가락으로 로그인하기
fingerprint-first-run-text = 손가락을 등록하면 암호를 입력하지 않고 로그인하고 화면 잠금을 풉니다.
fingerprint-first-run-add = 지문 등록…
