# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Fingerprints in Users & Groups (settings/src/pages/fingerprint.rs)
fingerprint-heading = Fingerprint
fingerprint-heading-other = Fingerprints of { $name }
fingerprint-footnote = Rest a finger on the fingerprint reader to log in and to unlock the screen. The reader keeps the fingerprints, and no program can read them. Your password always works too.
fingerprint-footnote-other = A finger logs in to the account of { $name } and unlocks its screen.
fingerprint-none = No fingerprint is set up
fingerprint-none-text = Log in and unlock the screen with a touch.
fingerprint-none-text-other = { $name } logs in with the password.
fingerprint-finger = Finger { $number }
fingerprint-add-row = Another finger
fingerprint-add-text = Up to { $max } fingers for each user.
fingerprint-max = You have all { $max } fingers. Remove one to add another.
fingerprint-add = Add…
fingerprint-remove = Remove
fingerprint-remove-named = Remove { $name }
fingerprint-rename = Change { $name }
fingerprint-rename-title = Which finger is this?
fingerprint-name = Finger
# The list of fingers. The service keeps the part after "fingerprint-"
fingerprint-right-thumb = Right thumb
fingerprint-right-index = Right index finger
fingerprint-right-middle = Right middle finger
fingerprint-right-ring = Right ring finger
fingerprint-right-little = Right little finger
fingerprint-left-thumb = Left thumb
fingerprint-left-index = Left index finger
fingerprint-left-middle = Left middle finger
fingerprint-left-ring = Left ring finger
fingerprint-left-little = Left little finger
fingerprint-save = Save
fingerprint-keyring = Open saved passwords at login
fingerprint-keyring-text = A finger at the login screen also opens the passwords that your apps saved.
fingerprint-keyring-again = Off, because a finger was added on this device. Turn it on again.
fingerprint-keyring-renew = Works again after your next login with the password.

fingerprint-cancel = Cancel
fingerprint-continue = Continue
fingerprint-done = Done
fingerprint-again = Try Again
fingerprint-later = Set Up Later
fingerprint-password = Password
fingerprint-password-needed = Enter your login password to continue.
fingerprint-password-other = Enter your own login password to continue, not the password of { $name }.
fingerprint-finger-needed = Touch the fingerprint reader with a finger that is already set up, or enter your login password.
fingerprint-finger-other = Touch the fingerprint reader with your own finger, or enter your own login password, not the password of { $name }.
fingerprint-password-wrong = The password is incorrect.
fingerprint-wait = { $minutes ->
    [one] Too many wrong passwords. Try again in a minute.
   *[other] Too many wrong passwords. Try again in { $minutes } minutes.
}
fingerprint-busy = The fingerprint reader is in use. Try again in a moment.
fingerprint-cancelled = The screen was locked or the device slept, so the reader stopped. No finger was added.
fingerprint-full = This user has all fingers. Remove one first.
fingerprint-no-space = The reader has no room for more fingers. Remove one first.
fingerprint-timeout = The reader felt no finger for a minute.
fingerprint-denied = You can’t change these fingerprints.
fingerprint-failed = The fingerprint reader doesn’t answer. Try again in a moment.

fingerprint-add-title = Add a Fingerprint
fingerprint-add-title-other = Add a Fingerprint for { $name }
fingerprint-scan-start = Rest your finger on the fingerprint reader
fingerprint-scan-start-sub = Lift the finger when the picture changes.
fingerprint-scan-new = Now rest the new finger on the fingerprint reader
fingerprint-scan-again = Lift your finger, then touch again
fingerprint-scan-left = { $count ->
    [0] Almost done
    [one] One more touch
   *[other] { $count } more touches
}
fingerprint-hint-partial = Cover more of the sensor.
fingerprint-hint-unclear = Not clear. Keep the finger there a little longer.
fingerprint-hint-dirty = Clean the sensor, then touch again.
fingerprint-hint-slow = Hold the finger still.
fingerprint-hint-fast = Too fast. Keep the finger there a little longer.
fingerprint-added = Fingerprint added
fingerprint-added-text = This finger now logs you in and unlocks the screen.
fingerprint-added-other = This finger works after the first login with the password.
fingerprint-failed-title = Nothing was changed
fingerprint-remove-title = Remove this fingerprint?
fingerprint-remove-text = “{ $name }” will no longer log in or unlock the screen.
fingerprint-removed = Fingerprint removed

fingerprint-keyring-title = Open Saved Passwords at Login
fingerprint-keyring-intro = Your login password is sealed in the secure part of this device, and only a finger opens it. Enter it to continue.
fingerprint-keyring-touch1 = Touch the fingerprint reader with your finger
fingerprint-keyring-touch1-sub = Two touches let this open your saved passwords at login.
fingerprint-keyring-touch2 = Now once more, as a test
fingerprint-keyring-touch2-sub = Lift the finger first.
fingerprint-keyring-done = Saved passwords open at login
fingerprint-keyring-done-text = From your next login, one touch is enough.
fingerprint-no-match = Not recognized. Lift the finger and touch again.

fingerprint-first-run-title = Log in with a touch
fingerprint-first-run-text = Set up a finger, and you log in and unlock the screen without typing your password.
fingerprint-first-run-add = Set Up Fingerprint…
