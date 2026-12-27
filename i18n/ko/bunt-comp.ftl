# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# 스크린샷(⇧⌘3, ⇧⌘4) 파일 이름. macOS처럼 "스크린샷 2026-10-29 오전 9.52.13"
screenshot-file = 스크린샷 { $date } { $period } { $time }
screenshot-am = 오전
screenshot-pm = 오후
# 스크린샷 알림
screenshot-title = 스크린샷
screenshot-saved = 사진 폴더에 저장했습니다: { $name }
screenshot-copied = 클립보드에 복사했습니다.
screenshot-failed = 스크린샷을 찍지 못했습니다.
# 화면 기록(⇧⌘5의 전체 화면 기록, 선택 부분 기록) 파일 이름. macOS처럼 "화면 기록 2026-10-30 오후 3.12.45"
recording-file = 화면 기록 { $date } { $period } { $time }
# 화면 기록 알림. $name: 저장한 파일 이름
recording-title = 화면 기록
recording-saved = 화면 기록을 저장했습니다: { $name }
recording-failed = 화면 기록을 저장하지 못했습니다.
recording-unavailable = 화면을 기록할 수 없습니다. 화면 기록 도구(GStreamer)가 설치되어 있지 않습니다.
# 로그아웃할 때 정한 시간 안에 닫히지 않은 윈도우가 있어 그만뒀을 때의 알림. $app: 그 윈도우의 제목
logout-cancelled-title = 로그아웃 취소됨
logout-cancelled-body = ‘{ $app }’이(가) 닫히지 않아 로그아웃을 중단했습니다. 앱을 종료한 다음 다시 로그아웃하십시오.
# 다시 시작하거나 시스템을 종료할 때의 같은 알림
restart-cancelled-title = 다시 시작 취소됨
restart-cancelled-body = ‘{ $app }’이(가) 닫히지 않아 다시 시작을 중단했습니다. 앱을 종료한 다음 다시 시작하십시오.
power-off-cancelled-title = 시스템 종료 취소됨
power-off-cancelled-body = ‘{ $app }’이(가) 닫히지 않아 시스템 종료를 중단했습니다. 앱을 종료한 다음 다시 시스템을 종료하십시오.
# 윈도우가 다 닫힌 뒤 시스템이 거절했을 때의 알림 제목. 본문은 시스템이 보낸 글이다
restart-failed-title = 다시 시작할 수 없음
power-off-failed-title = 시스템을 종료할 수 없음
