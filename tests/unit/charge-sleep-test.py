#!/usr/bin/python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Runs the suspend job of the TB375FC (charge-sleep) against a simulated tablet: a copy of
the files in /sys that it uses, and a clock that jumps. Hours of sleep take a moment.

    tests/unit/charge-sleep-test.py [path of charge-sleep]
"""

import bisect
import multiprocessing
import os
import pathlib
import re
import shutil
import struct
import sys
import tempfile
import types

HERE = pathlib.Path(__file__).resolve().parent
JOB = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else (
    HERE / "../../bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/charge-sleep")
EVENT = struct.Struct("llHHi")
CHIP = "devices/platform/i2c/5-0034/mt6375-tcpc.8.auto"
RESUME_S = 0.3


class Tablet:
    top = None

    def __init__(self, charger=False, dock=False, lid=False, pump=False, mouse=False,
                 panel=False):
        self.root = pathlib.Path(tempfile.mkdtemp(dir=self.top))
        self.now = 1000.0
        self.asleep = 0.0
        self.sleeps = 0
        self.guards = 0
        self.lid = lid
        self.events = []
        self.order = 0
        self.irqs = {"pwr_rdy": 0, "detach": 0, "vbus_ov": 0, "chg_tout": 0,
                     "mt6375-tcpc.8.auto": 0, "1cc04000.spmi:pmic@9:rtc@580": 0, "ufshcd": 0}
        self.held_back = 0
        self.alarm = None
        self.fail = None
        self.no_alarm = False
        self.file("sys/class/power_supply/mt6375-charger/online", int(charger))
        self.file("sys/class/power_supply/mt6375-charger/status", "Charging")
        self.file("sys/class/power_supply/upm6720-direct/online", int(pump))
        self.file("sys/class/rtc/rtc0/wakealarm", "")
        self.file("sys/module/mt6375_charger/parameters/sleep_check_ms", 0)
        self.file("sys/module/mt6375_charger/parameters/sleep_checks", 0)
        self.file("sys/power/wakeup_count", 5)
        self.source("wakeup0", "1cc04000.spmi:pmic@4:keys")
        self.source("wakeup1", "1cc04000.spmi:pmic@9:rtc@580")
        self.source("wakeup2", "tcpm-source-psy-mt6375-tcpc.8.auto",
                    "devices/x/power_supply/tcpm")
        self.source("wakeup3", "goodix_fp")
        self.source("wakeup4", "usb1", "devices/platform/soc/11201000.usb/11200000.usb/usb1")
        self.file("run/buntos/woke", "stale")
        self.file(f"sys/{CHIP}/power/wakeup", "enabled")
        link = self.root / "sys/bus/i2c/devices/5-0034"
        link.parent.mkdir(parents=True)
        link.symlink_to(self.root / "sys/devices/platform/i2c/5-0034")
        (self.root / "dev/input").mkdir(parents=True)
        self.writers = {}
        self.input("event0", "1cc04000.spmi:pmic@4:keys", "0019")
        if mouse:
            self.input("event7", "Mouse", "0003")
        self.input("event3", "Cover keyboard", "0019")
        # The compositor and the lock screen, as far as this job sees them
        self.panel = panel
        self.panel_at = None
        self.panel_stuck = False
        self.views = []
        self.lit = 0.0
        if panel:
            self.input("event5", "Touchscreen", "0018")
            self.file("sys/class/input/event5/device/capabilities/abs", "2658000 0")
            self.file("sys/class/power_supply/mm8013/capacity", 63)
            self.file("sys/class/power_supply/mt6375-charger/input_current_limit", 2000000)
            self.screen(False)
        if dock:
            self.dock()
        self.interrupts()
        self.job = self.load()

    def file(self, path, value):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"{value}\n")

    def screen(self, on):
        self.screen_on = on
        self.file("sys/class/drm/card1-DSI-1/enabled", "enabled" if on else "disabled")
        self.file("sys/class/drm/card1-DSI-1/dpms", "On" if on else "Off")

    def compositor(self, seconds):
        """Turns the screen on or off 0.3 seconds after the file asks for it"""
        if not self.panel:
            return
        path = self.root / "run/buntos/charge-view"
        view = path.read_text().strip() if path.exists() else None
        if view and view not in self.views:
            self.views.append(view)
        if self.screen_on:
            self.lit += seconds
        want = view is not None and (self.screen_on or view.startswith("show"))
        if want == self.screen_on or self.panel_stuck:
            self.panel_at = None
        elif self.panel_at is None:
            self.panel_at = self.now + 0.3
        elif self.now >= self.panel_at:
            self.screen(want)

    def text(self, path):
        return (self.root / path).read_text().strip()

    def bump(self, path):
        self.file(path, int(self.text(path)) + 1)

    def source(self, name, title, place=None):
        path = self.root / "sys" / (place or f"devices/{name}") / "wakeup" / name
        path.mkdir(parents=True)
        for count in ("event_count", "wakeup_count", "active_time_ms"):
            (path / count).write_text("0\n")
        (path / "name").write_text(title + "\n")
        base = self.root / "sys/class/wakeup"
        base.mkdir(parents=True, exist_ok=True)
        (base / name).symlink_to(path)

    def input(self, event, name, bus):
        self.file(f"sys/class/input/{event}/device/name", name)
        self.file(f"sys/class/input/{event}/device/id/bustype", bus)
        fifo = self.root / "dev/input" / event
        os.mkfifo(fifo)
        self.writers[event] = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)

    def dock(self):
        self.undock()
        (self.root / "sys/class/typec/port0-partner/port0-partner.0/displayport").mkdir(
            parents=True)

    def undock(self):
        # Keep the old directory, so that its inode is not used again
        old = self.root / "sys/class/typec/port0-partner"
        if old.exists():
            old.rename(self.root / f"gone{self.now}-{len(os.listdir(self.root))}")

    def interrupts(self):
        lines = ["           CPU0       CPU1"]
        for i, (name, count) in enumerate(self.irqs.items()):
            lines.append(f"{200 + i:4}: {count:10} {0:10}  mt6375-irqs {i:3} Edge      {name}")
        lines.append("IPI0:          1          2       Rescheduling interrupts")
        self.file("proc/interrupts", "\n".join(lines))

    # What happens at a time. Each returns True when it wakes the system
    def port(self):
        if self.sleeping and self.muted:
            self.held_back += 1
            return False
        self.irqs["mt6375-tcpc.8.auto"] += 1
        self.bump("sys/class/wakeup/wakeup2/wakeup_count")
        return True

    def charger(self, on):
        self.file("sys/class/power_supply/mt6375-charger/online", int(on))
        self.irqs["pwr_rdy" if on else "detach"] += 1
        return self.port()

    def irq(self, name):
        self.irqs[name] += 1
        return True

    def timer(self):
        """An alarm of somebody else, through the same RTC"""
        self.bump("sys/class/wakeup/wakeup1/wakeup_count")
        return self.irq("1cc04000.spmi:pmic@9:rtc@580")

    def key(self):
        self.bump("sys/class/wakeup/wakeup0/event_count")
        return True

    def lid_to(self, closed):
        self.lid = closed
        return not closed

    def move(self, etype=2, code=0, value=1, event="event7"):
        os.write(self.writers[event], EVENT.pack(0, 0, etype, code, value))
        return False

    def hub(self):
        """A plug at the dock, which its hub counts"""
        self.bump("sys/class/wakeup/wakeup4/wakeup_count")
        return self.port()

    def plug_dock(self, after=1.0):
        self.at(self.now + after - 1000, self.dock)
        return self.port()

    def at(self, when, what, *args):
        """`when`: seconds after the job began"""
        self.order += 1
        bisect.insort(self.events, (1000.0 + when, self.order, what, args),
                      key=lambda event: event[:2])

    def every(self, step, until, what, start=0.25):
        while start < until:
            self.at(start, what)
            start += step

    sleeping = False

    def run_until(self, end):
        """The clock goes on. Asleep, it stops at the first thing that wakes the system"""
        done = 0
        woke = False
        while done < len(self.events) and self.events[done][0] <= end and not woke:
            when, _, what, args = self.events[done]
            done += 1
            self.now = max(self.now, when)
            woke = what(*args) and self.sleeping
        if done:
            # Events that came meanwhile are later than the ones done
            del self.events[:done]
            self.interrupts()
        if not woke:
            self.now = max(self.now, end)
        return woke

    def suspend(self):
        self.sleeps += 1
        assert self.sleeps < 5000, "a fast loop"
        assert not self.panel or not self.screen_on, "a sleep with the screen on"
        if self.fail:
            code = self.fail()
            self.interrupts()
            if code:
                self.now += 0.1
                return code
        self.sleeping = True
        chip = self.root / f"sys/{CHIP}/power/wakeup"
        self.muted = chip.exists() and chip.read_text().strip() != "enabled"
        start = self.now
        end = self.alarm if self.alarm is not None else 1e9
        assert self.events or self.alarm is not None, "it would sleep for ever"
        if not self.run_until(end):
            self.alarm = None
            self.file("sys/class/rtc/rtc0/wakealarm", "")
            self.timer()
        self.sleeping = False
        self.asleep += self.now - start
        self.irqs["mt6375-tcpc.8.auto"] += self.held_back
        self.held_back = 0
        if self.text("sys/class/power_supply/mt6375-charger/online") == "1":
            self.bump("sys/module/mt6375_charger/parameters/sleep_checks")
        self.interrupts()
        self.run_until(self.now + RESUME_S)
        return 0

    def load(self):
        code = JOB.read_text()
        code = re.sub('"(/(?:sys|proc|run|dev|var)/)', lambda m: f'"{self.root}{m[1]}', code)
        job = types.ModuleType("charge_sleep")
        exec(compile(code, str(JOB), "exec"), job.__dict__)

        def awake(seconds):
            self.run_until(self.now + seconds)
            self.compositor(seconds)

        clock = types.SimpleNamespace(
            CLOCK_BOOTTIME=0, time=lambda: self.now, monotonic=lambda: self.now,
            clock_gettime=lambda which: self.now, sleep=awake,
            strftime=lambda form: f"{self.now - 1000:9.2f}")
        job.time = clock

        def select(fds, _w, _x, timeout):
            self.run_until(self.now + timeout)
            return [], [], []

        job.select = types.SimpleNamespace(select=select)
        process = types.SimpleNamespace(terminate=lambda: None, wait=lambda: None)
        job.subprocess = types.SimpleNamespace(Popen=lambda *a, **k: process)
        job.suspend_once = self.suspend
        job.lid_closed = lambda: self.lid
        job.guard = lambda: setattr(self, "guards", self.guards + 1)
        write = job.write

        def note_alarm(path, value):
            if path.endswith("wakealarm"):
                if self.no_alarm:
                    return False
                value = str(value)
                self.alarm = (self.now + int(value[1:]) if value.startswith("+") else
                              float(value) if value != "0" else None)
                self.file("sys/class/rtc/rtc0/wakealarm", int(self.alarm) if self.alarm else "")
                return True
            return write(path, value)

        job.write = note_alarm
        return job

    def run(self):
        """Returns the reason in the log, what the lock screen reads, and the exit code"""
        sys.argv = ["charge-sleep"]
        code = self.job.main()
        self.log = self.text("var/log/buntos-charge/sleep.log")
        why = self.log.splitlines()[-1].split("end: ")[1].split(",")[0]
        assert self.text(f"sys/{CHIP}/power/wakeup") == "enabled", "the port stays muted"
        return why, self.text("run/buntos/woke"), code

    def awake(self):
        return (self.now - 1000 - self.asleep) / (self.now - 1000)


TESTS = []


def test(run):
    TESTS.append(run)
    return run


def same(got, want):
    assert got == want, f"{got}, not {want}"


@test
def a_dock_that_reports_the_lost_link_leaves_the_screens_off():
    t = Tablet(dock=True)
    t.at(0.25, t.port)
    t.at(3600, t.key)
    same(t.run(), ("power key", "person", 0))
    same(t.sleeps, 2)


@test
def the_same_with_a_charger():
    t = Tablet(dock=True, charger=True)
    t.at(0.25, t.port)
    t.at(605, t.key)
    same(t.run(), ("power key", "person", 0))
    assert t.guards >= 15, t.guards


def never_stops(step, charger):
    t = Tablet(dock=True, charger=charger)
    t.every(step, 2 * 3600, t.port)
    t.at(2 * 3600 + 0.1, t.key)
    why, who, code = t.run()
    assert who == "person" and code == 0, why
    # The alarm of a charger alone keeps it awake for 3 % of the time here
    assert t.awake() < (0.06 if charger else 0.03), t.awake()
    return f"awake {t.awake():.1%} of 2 h, {t.sleeps} sleeps"


@test
def a_dock_that_speaks_5_times_a_second_gets_muted():
    return never_stops(0.2, False)


@test
def a_dock_that_speaks_5_times_a_second_gets_muted_with_a_charger():
    return never_stops(0.2, True)


@test
def a_dock_that_speaks_every_second_gets_muted():
    return never_stops(1, False)


@test
def a_dock_that_speaks_every_3_seconds_gets_muted_with_a_charger():
    return never_stops(3, True)


@test
def a_dock_that_speaks_every_20_seconds_gets_muted():
    return never_stops(20, False)


@test
def a_muted_port_does_not_stop_the_power_key_or_the_lid():
    for what, want in ((lambda t: t.key, "power key"), (lambda t: lambda: t.lid_to(False), "lid")):
        t = Tablet(dock=True, lid=want == "lid")
        t.every(1, 1000, t.port)
        t.at(1000.6, what(t))
        why, who, code = t.run()
        assert why.startswith(("key", want)) and who == "person", why


@test
def a_dock_that_speaks_now_and_then_is_not_muted():
    t = Tablet(dock=True)
    t.every(300, 7200, t.port)
    t.at(7201, t.key)
    t.run()
    assert "muted" not in t.log


@test
def a_port_that_was_left_muted_is_free_again():
    t = Tablet(dock=True)
    t.file(f"sys/{CHIP}/power/wakeup", "disabled")
    t.at(50, t.port)
    t.at(100, t.key)
    same(t.run()[1], "person")
    same(t.sleeps, 2)


@test
def a_timer_ends_the_job_as_before():
    for charger, why in ((False, "plain"), (True, "woken early")):
        for with_port in (False, True):
            t = Tablet(dock=True, charger=charger)
            t.at(54, t.timer)
            if with_port:
                t.at(54.01, t.port)
            same(t.run(), (why, "other", 0))


@test
def a_timer_ends_the_job_while_the_port_is_muted():
    t = Tablet(dock=True)
    t.every(1, 400, t.port)
    t.at(1000, t.timer)
    same(t.run(), ("plain", "other", 0))
    # In the middle of a mute
    t = Tablet(dock=True)
    t.every(1, 4000, t.port)
    t.at(300, t.timer)
    same(t.run(), ("plain", "other", 0))


@test
def a_full_battery_goes_on_being_watched():
    t = Tablet(charger=True)
    t.at(100, lambda: t.file("sys/class/power_supply/mt6375-charger/status", "Full"))
    t.at(605, t.key)
    same(t.run(), ("power key", "person", 0))
    assert "st=Full" in t.log
    checks = t.log.count(": t=")
    assert 50 <= checks <= 62, checks


@test
def a_complaint_of_the_charger_ends_the_job_as_before():
    for name in ("chg_tout", "vbus_ov"):
        for with_port in (False, True):
            t = Tablet(charger=True)
            t.at(54, t.irq, name)
            if with_port:
                t.at(54, t.port)
            same(t.run(), ("woken early", "other", 0))


@test
def the_fingerprint_sensor_ends_the_job_for_a_person():
    t = Tablet(charger=True, dock=True)
    t.at(54, lambda: t.bump("sys/class/wakeup/wakeup3/wakeup_count") or True)
    same(t.run(), ("finger", "person", 0))


@test
def an_alarm_or_a_finger_while_the_port_talks_ends_the_job():
    for charger in (False, True):
        t = Tablet(dock=True, charger=charger)
        t.at(54, t.port)
        t.at(55, t.timer)
        same(t.run(), ("other", "other", 0))
        t = Tablet(dock=True, charger=charger)
        t.at(54, t.port)
        t.at(55, lambda: t.bump("sys/class/wakeup/wakeup3/wakeup_count"))
        same(t.run(), ("finger", "person", 0))


@test
def the_hub_of_the_dock_does_not_end_the_job():
    for charger in (False, True):
        t = Tablet(dock=True, charger=charger)
        t.at(54, t.hub)
        t.at(55, t.hub)
        t.at(205, t.key)
        same(t.run()[1], "person")


@test
def the_alarm_of_another_program_is_kept():
    # A plain sleep does not touch it
    t = Tablet()
    t.job.write(f"{t.root}/sys/class/rtc/rtc0/wakealarm", 9000)
    t.at(50, t.key)
    t.run()
    same(t.alarm, 9000)
    # Before, in and after a mute
    for when in (1003, 1012, 5000):
        t = Tablet(dock=True)
        t.job.write(f"{t.root}/sys/class/rtc/rtc0/wakealarm", when)
        t.every(0.2, 30, t.port)
        t.at(9000, t.key)
        assert t.run()[1] == "other" and abs(t.now - when) < 12, (when, t.now)


@test
def without_an_alarm_a_charger_still_gets_a_plain_suspend():
    t = Tablet(charger=True)
    t.no_alarm = True
    t.at(50, t.key)
    same(t.run(), ("power key", "person", 0))
    same(t.sleeps, 1)


@test
def the_keys_of_the_cover_count_only_while_the_pump_runs():
    t = Tablet(charger=True, pump=True)
    t.at(100, t.move, 1, 30, 1, "event3")
    same(t.run(), ("input", "person", 0))
    t = Tablet(charger=True, pump=True, lid=True)
    t.at(100, t.move, 1, 30, 1, "event3")
    t.at(200, t.lid_to, False)
    same(t.run()[0], "lid")
    t = Tablet(charger=True, dock=True)
    t.at(54, t.port)
    t.at(55, t.move, 1, 30, 1, "event3")
    t.at(105, t.key)
    same(t.run()[0], "power key")


@test
def a_click_just_before_a_suspend_is_not_lost():
    t = Tablet(dock=True, mouse=True, charger=True)
    guard = t.job.guard
    t.job.guard = lambda: guard() or t.move(1, 0x110, 1)
    t.at(605, t.key)
    same(t.run(), ("input", "person", 0))


@test
def a_charger_that_comes_is_watched_and_one_that_goes_is_not():
    t = Tablet()
    t.at(100, t.charger, True)
    t.at(300, t.charger, False)
    t.at(900, t.key)
    same(t.run(), ("power key", "person", 0))
    assert "start: " in t.log and "unplugged: plain suspend" in t.log
    assert 15 <= t.sleeps <= 24, t.sleeps


@test
def a_charger_shows_the_battery_for_5_seconds_and_the_tablet_sleeps_on():
    t = Tablet(panel=True)
    t.at(1000, t.charger, True)
    t.at(1060, t.key)
    same(t.run(), ("power key", "person", 0))
    same(t.views, ["show 63 charging"])
    assert 5.4 <= t.lit <= 6.2, t.lit
    assert not t.screen_on and t.asleep > 1040, t.asleep


@test
def each_new_plug_shows_it_and_a_check_does_not():
    t = Tablet(panel=True)
    t.at(100, t.charger, True)
    t.at(700, t.charger, False)
    t.at(800, t.charger, True)
    t.at(1000, t.key)
    t.run()
    same(t.log.count("view: show"), 2)


@test
def a_charger_from_the_start_and_an_unplug_show_nothing():
    t = Tablet(panel=True, charger=True)
    t.at(100, t.charger, False)
    t.at(200, t.key)
    t.run()
    same(t.views, [])


@test
def a_closed_lid_keeps_the_screen_off_for_a_charger():
    t = Tablet(panel=True, lid=True)
    t.at(100, t.charger, True)
    t.at(200, t.key)
    same(t.run(), ("power key", "person", 0))
    same((t.views, t.lit), ([], 0.0))


@test
def a_lid_that_closes_ends_the_view():
    t = Tablet(panel=True)
    t.at(100, t.charger, True)
    t.at(103, t.lid_to, True)
    t.at(200, t.key)
    t.run()
    assert 1 < t.lit < 4, t.lit


@test
def a_touch_a_key_or_the_cover_in_the_view_ends_the_job_with_the_screen_on():
    for what, args, end in (("move", (3, 0x39, 7, "event5"), "input"),
                            ("move", (1, 0x14a, 1, "event5"), "input"),
                            ("move", (1, 30, 1, "event3"), "input"),
                            ("key", (), "key")):
        t = Tablet(panel=True)
        t.at(100, t.charger, True)
        t.at(103, getattr(t, what), *args)
        why, who, code = t.run()
        assert why.startswith(end) and (who, code) == ("person", 0), why
        same((t.text("run/buntos/charge-view"), t.screen_on), ("end", True))


@test
def a_finger_that_goes_or_moves_on_the_way_does_not():
    t = Tablet(panel=True)
    t.at(100, t.charger, True)
    t.at(103, t.move, 3, 0x39, -1, "event5")
    t.at(103, t.move, 3, 0x35, 900, "event5")
    t.at(200, t.key)
    same(t.run(), ("power key", "person", 0))


@test
def a_charger_that_goes_in_the_view_ends_it():
    t = Tablet(panel=True)
    t.at(100, t.charger, True)
    t.at(103, t.charger, False)
    t.at(300, t.key)
    same(t.run(), ("power key", "person", 0))
    assert t.lit < 4 and "unplugged: plain suspend" in t.log, t.lit


@test
def a_loose_plug_does_not_light_the_screen_again_and_again():
    t = Tablet(panel=True)
    for i in range(20):
        t.at(100 + i, t.charger, i % 2 == 0)
    t.at(400, t.key)
    t.run()
    assert t.log.count("view: show") <= 2, t.log.count("view: show")


@test
def without_a_compositor_that_shows_it_the_tablet_sleeps_on():
    t = Tablet(panel=True)
    t.panel_stuck = True
    t.at(100, t.charger, True)
    t.at(200, t.key)
    same(t.run(), ("power key", "person", 0))
    assert "the screen did not come on" in t.log


@test
def a_screen_that_stays_on_ends_the_job_and_nothing_sleeps():
    t = Tablet(panel=True)
    t.at(100, t.charger, True)
    t.at(105, setattr, t, "panel_stuck", True)
    same(t.run(), ("the screen stays on", "other", 0))


@test
def a_slow_charger_and_a_full_battery_are_told():
    t = Tablet(panel=True)
    t.file("sys/class/power_supply/mt6375-charger/input_current_limit", 500000)
    t.at(100, t.charger, True)
    t.at(200, t.key)
    t.run()
    same(t.views, ["show 63 charging", "show 63 slow"])
    t = Tablet(panel=True)
    t.file("sys/class/power_supply/mm8013/capacity", 100)
    t.at(100, t.charger, True)
    t.at(200, t.key)
    t.run()
    same(t.views, ["show 100 full"])


@test
def the_dock_pulled_out_and_plugged_in_stays_dark():
    t = Tablet(dock=True)
    t.at(50, lambda: t.undock() or t.port())
    t.at(100, t.plug_dock)
    t.at(200, t.key)
    same(t.run(), ("power key", "person", 0))
    same(t.sleeps, 3)


@test
def a_new_dock_with_a_closed_lid_can_make_a_clamshell():
    for charger in (False, True):
        t = Tablet(lid=True, charger=charger)
        t.at(54, t.plug_dock)
        same(t.run(), ("dock", "other", 0))
        assert t.now - 1054 < 3


@test
def an_old_dock_with_a_closed_lid_does_not():
    t = Tablet(lid=True, dock=True)
    t.at(0.25, t.port)
    t.at(54, t.port)
    t.at(100, t.lid_to, False)
    same(t.run(), ("lid", "person", 0))


@test
def a_mouse_counts_while_the_system_is_up_for_a_moment():
    t = Tablet(dock=True, mouse=True)
    t.at(0, t.move)
    t.at(50, t.port)
    t.at(51, t.move)
    same(t.run(), ("input", "person", 0))
    # A key that is let go, or a hand on the mouse on the way to sleep, does not
    t = Tablet(dock=True, mouse=True)
    t.move()
    t.at(50, t.port)
    t.at(51, t.move, 1, 30, 0)
    t.at(100, t.key)
    same(t.run()[0], "power key")


@test
def a_move_on_the_way_to_sleep_does_not_end_it_later():
    for charger in (False, True):
        t = Tablet(dock=True, mouse=True, charger=charger)
        t.fail = lambda: t.move() and 0
        t.at(50, t.port)
        t.at(100, t.key)
        same(t.run()[0], "power key")
        # A click does
        t = Tablet(dock=True, mouse=True, charger=charger)
        t.fail = lambda: t.move(1, 0x110, 1) and 0
        t.at(50, t.port)
        t.at(100, t.key)
        same(t.run()[0], "input")


@test
def a_port_that_stops_each_suspend_does_not_keep_it_awake():
    shares = []
    for charger in (False, True):
        t = Tablet(dock=True, charger=charger)
        # Stops only a suspend with the guard, as the kernel does
        guarded = []
        guard = t.job.guard_wakeups
        t.job.guard_wakeups = lambda count: guarded.append(1) or guard(count)
        t.fail = lambda: bool(guarded and guarded.pop() and t.port())
        t.at(3600, t.key)
        same(t.run()[1], "person")
        shares.append(t.awake())
        assert t.awake() < (0.02, 0.3)[charger], t.awake()
    return "awake {:.1%} of 1 h, {:.1%} with a charger".format(*shares)


@test
def a_dock_that_speaks_now_and_then_is_not_muted_with_a_charger():
    t = Tablet(dock=True, charger=True)
    t.every(300, 7200, t.port)
    t.at(7201, t.key)
    t.run()
    assert "muted" not in t.log


@test
def a_timer_just_before_the_end_of_a_mute_ends_the_job():
    # The first mute begins with the third message and lasts 10 s
    probe = Tablet(dock=True)
    probe.every(3, 8, probe.port)
    probe.at(100, probe.key)
    probe.run()
    line = next(line for line in probe.log.splitlines() if "muted for" in line)
    end = float(line.split()[0]) + 10
    for before in (0.2, 0.5, 0.9, 5):
        t = Tablet(dock=True)
        t.every(3, 8, t.port)
        t.at(end - before, t.timer)
        t.at(100, t.key)
        same(t.run()[:2], ("plain", "other"))


@test
def a_press_while_the_port_talks_ends_the_job():
    t = Tablet(dock=True)
    t.at(50, t.port)
    t.at(51, t.key)
    why, who, code = t.run()
    assert why.startswith("key (let go") and (who, code) == ("person", 0), why


@test
def a_press_before_the_job_ends_it_without_a_sleep():
    t = Tablet(dock=True)
    t.job.noted_keys = lambda: -1
    why, who, code = t.run()
    assert why.startswith("key") and who == "person" and t.sleeps == 0


@test
def a_message_on_the_way_to_sleep_does_not_end_the_job():
    for charger in (False, True):
        t = Tablet(dock=True, charger=charger)
        fails = [1, 1]
        t.fail = lambda: fails.pop() if fails and t.port() else 0
        t.at(305, t.key)
        same(t.run(), ("power key", "person", 0))


@test
def a_suspend_that_fails_is_reported_as_before():
    t = Tablet()
    t.fail = lambda: 1
    same(t.run(), ("suspend failed", "other", 1))
    same(t.sleeps, 6)
    t = Tablet(charger=True)
    t.fail = lambda: 1
    same(t.run(), ("suspend failed", "other", 0))


@test
def the_charge_pump_keeps_it_up():
    t = Tablet(charger=True, pump=True, mouse=True)
    t.at(100, lambda: t.file("sys/class/power_supply/upm6720-direct/online", 0))
    t.at(205, t.key)
    same(t.run(), ("power key", "person", 0))
    assert t.asleep > 90
    t = Tablet(charger=True, pump=True, mouse=True)
    t.at(100, t.move)
    same(t.run(), ("input", "person", 0))
    same(t.sleeps, 0)


@test
def without_the_files_of_the_port_it_is_a_plain_suspend():
    t = Tablet()
    shutil.rmtree(t.root / "sys/devices/platform")
    t.at(50, t.irq, "ufshcd")
    sys.argv = ["charge-sleep"]
    same(t.job.main(), 0)
    same(t.text("run/buntos/woke"), "other")
    same(t.sleeps, 1)


def attempt(index):
    run = TESTS[index]
    name = run.__name__.replace("_", " ")
    with tempfile.TemporaryDirectory() as top:
        Tablet.top = top
        try:
            more = run()
            return True, f"pass  {name}{f': {more}' if more else ''}"
        except Exception as e:
            return False, f"FAIL  {name}: {type(e).__name__}: {e}"


def main():
    with multiprocessing.get_context("fork").Pool(4) as pool:
        results = pool.map(attempt, range(len(TESTS)), 1)
    for _, line in results:
        print(line)
    failed = sum(not ok for ok, _ in results)
    print(f"{len(TESTS)} tests, {failed} failed")
    return failed != 0


if __name__ == "__main__":
    sys.exit(main())
