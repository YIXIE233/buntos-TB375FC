# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# 截屏（⇧⌘3、⇧⌘4）的文件名，与 macOS 相同："截屏2026-10-29 上午9.52.13"
screenshot-file = 截屏{ $date } { $period }{ $time }
screenshot-am = 上午
screenshot-pm = 下午
# 截屏通知
screenshot-title = 截屏
screenshot-saved = 已存储到“图片”：{ $name }
screenshot-copied = 已复制到剪贴板。
screenshot-failed = 无法截屏。
# 录屏（⇧⌘5 的录制整个屏幕、录制所选部分）的文件名，与 macOS 相同：
# "录屏2026-10-30 下午3.12.45"
recording-file = 录屏{ $date } { $period }{ $time }
# 录屏通知。$name：存储的文件名
recording-title = 录屏
recording-saved = 已存储录屏：{ $name }
recording-failed = 无法存储录屏。
recording-unavailable = 无法录制屏幕。未安装录屏工具（GStreamer）。
# 退出登录时有窗口未能按时关闭。$app：该窗口的标题
logout-cancelled-title = 已取消退出登录
logout-cancelled-body = “{ $app }”未关闭，因此已取消退出登录。请退出该应用后再次退出登录。
# 重新启动或关机时的同类通知
restart-cancelled-title = 已取消重新启动
restart-cancelled-body = “{ $app }”未关闭，因此已取消重新启动。请退出该应用后再次重新启动。
power-off-cancelled-title = 已取消关机
power-off-cancelled-body = “{ $app }”未关闭，因此已取消关机。请退出该应用后再次关机。
# 所有窗口关闭后系统拒绝时的通知标题。正文为系统返回的信息
restart-failed-title = 无法重新启动
power-off-failed-title = 无法关机
