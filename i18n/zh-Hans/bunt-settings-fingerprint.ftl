# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Fingerprints in Users & Groups (settings/src/pages/fingerprint.rs)
fingerprint-heading = 指纹
fingerprint-heading-other = { $name } 的指纹
fingerprint-footnote = 将手指放在指纹读取器上即可登录和解锁屏幕。指纹只保存在读取器中，任何程序都无法读取。密码始终可用。
fingerprint-footnote-other = 用已添加的手指可登录 { $name } 的账户并解锁其屏幕。
fingerprint-none = 尚未设置指纹
fingerprint-none-text = 轻触即可登录和解锁屏幕。
fingerprint-none-text-other = { $name } 使用密码登录。
fingerprint-finger = 手指 { $number }
fingerprint-add-row = 其他手指
fingerprint-add-text = 每位用户最多 { $max } 个手指。
fingerprint-max = 已添加全部 { $max } 个手指。如需添加其他手指，请先移除一个。
fingerprint-add = 添加…
fingerprint-remove = 移除
fingerprint-remove-named = 移除{ $name }
fingerprint-rename = 更改{ $name }
fingerprint-rename-title = 这是哪个手指？
fingerprint-name = 手指
# The list of fingers. The service keeps the part after "fingerprint-"
fingerprint-right-thumb = 右手拇指
fingerprint-right-index = 右手食指
fingerprint-right-middle = 右手中指
fingerprint-right-ring = 右手无名指
fingerprint-right-little = 右手小指
fingerprint-left-thumb = 左手拇指
fingerprint-left-index = 左手食指
fingerprint-left-middle = 左手中指
fingerprint-left-ring = 左手无名指
fingerprint-left-little = 左手小指
fingerprint-save = 保存
fingerprint-keyring = 登录时打开已存储的密码
fingerprint-keyring-text = 在登录屏幕上使用手指时，也会打开 App 存储的密码。
fingerprint-keyring-again = 由于此设备上添加了手指，该功能已关闭。请重新打开。
fingerprint-keyring-renew = 下次使用密码登录后将恢复。

fingerprint-cancel = 取消
fingerprint-continue = 继续
fingerprint-done = 完成
fingerprint-again = 重试
fingerprint-later = 稍后设置
fingerprint-password = 密码
fingerprint-password-needed = 请输入登录密码以继续。
fingerprint-password-other = 请输入您自己的登录密码以继续，而不是 { $name } 的密码。
fingerprint-finger-needed = 用已设置的手指触摸指纹读取器，或输入登录密码。
fingerprint-finger-other = 用您自己的手指触摸指纹读取器，或输入您自己的登录密码，而不是 { $name } 的密码。
fingerprint-password-wrong = 密码不正确。
fingerprint-wait = 密码多次错误。请在 { $minutes } 分钟后重试。
fingerprint-busy = 指纹读取器正在使用中。请稍后再试。
fingerprint-cancelled = 屏幕已锁定或设备已睡眠，因此读取器已停止。未添加手指。
fingerprint-full = 此用户的手指已满。请先移除一个。
fingerprint-no-space = 读取器已无空间。请先移除一个手指。
fingerprint-timeout = 读取器在一分钟内未感应到手指。
fingerprint-denied = 您无法更改这些指纹。
fingerprint-failed = 指纹读取器没有响应。请稍后再试。

fingerprint-add-title = 添加指纹
fingerprint-add-title-other = 为 { $name } 添加指纹
fingerprint-scan-start = 将手指放在指纹读取器上
fingerprint-scan-start-sub = 图案变化后抬起手指。
fingerprint-scan-new = 现在将新手指放在指纹读取器上
fingerprint-scan-again = 抬起手指，然后再次触摸
fingerprint-scan-left = { $count ->
    [0] 即将完成
   *[other] 还需 { $count } 次
}
fingerprint-hint-partial = 请覆盖更多传感器区域。
fingerprint-hint-unclear = 不够清晰。请让手指停留久一点。
fingerprint-hint-dirty = 请清洁传感器，然后再次触摸。
fingerprint-hint-slow = 请保持手指不动。
fingerprint-hint-fast = 太快了。请让手指停留久一点。
fingerprint-added = 已添加指纹
fingerprint-added-text = 现在可以用这个手指登录和解锁屏幕。
fingerprint-added-other = 首次使用密码登录后，即可使用这个手指。
fingerprint-failed-title = 未做任何更改
fingerprint-remove-title = 要移除此指纹吗？
fingerprint-remove-text = “{ $name }”将无法再登录或解锁屏幕。
fingerprint-removed = 已移除指纹

fingerprint-keyring-title = 登录时打开已存储的密码
fingerprint-keyring-intro = 登录密码会密封在此设备的安全区域中，只有手指才能打开。请输入密码以继续。
fingerprint-keyring-touch1 = 用手指触摸指纹读取器
fingerprint-keyring-touch1-sub = 触摸两次后，登录时即可打开已存储的密码。
fingerprint-keyring-touch2 = 请再触摸一次以进行测试
fingerprint-keyring-touch2-sub = 请先抬起手指。
fingerprint-keyring-done = 登录时将打开已存储的密码
fingerprint-keyring-done-text = 从下次登录开始，只需轻触一次。
fingerprint-no-match = 无法识别。请抬起手指并再次触摸。

fingerprint-first-run-title = 轻触即可登录
fingerprint-first-run-text = 设置手指后，无需输入密码即可登录和解锁屏幕。
fingerprint-first-run-add = 设置指纹…
