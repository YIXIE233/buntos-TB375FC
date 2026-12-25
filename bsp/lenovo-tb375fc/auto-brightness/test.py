#!/usr/bin/python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Test of ../mkosi.extra/usr/libexec/buntos/auto-brightness with simulated light, clock and backlight.

Needs no device: python3 test.py. Each test runs in simulated time, so all of them take about a second.
"""
import importlib.machinery, importlib.util, json, math, os, random, sys, tempfile, unittest

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "../mkosi.extra/usr/libexec/buntos/auto-brightness")
loader = importlib.machinery.SourceFileLoader("auto_brightness", SCRIPT)
ab = importlib.util.module_from_spec(importlib.util.spec_from_loader("auto_brightness", loader))
loader.exec_module(ab)


class Room:
    """A tablet in a room: the same loop as main(), with a simulated clock. The sensor has a new value every
    `period` seconds. `glow` is the light of the screen itself that comes back to the sensor, in lux at 100 %."""

    def __init__(self, lux=30, raw=41, top=100, period=1.0, curve=None, glow=0):
        self.lux, self.raw, self.top, self.period, self.glow = lux, raw, top, period, glow
        self.auto = ab.Auto(curve or ab.Curve(), top, fresh=period + 1)
        self.now, self.seen, self.sampled, self.sample = 0.0, -99.0, -99.0, 0
        self.writes = []    # (time, level)

    def light(self):
        lux = self.lux(self.now) if callable(self.lux) else self.lux
        return int(lux + self.glow * (self.raw / self.top) ** 2.2)

    def run(self, seconds):
        end = self.now + seconds
        while self.now < end:
            if self.now - self.sampled >= self.period:
                self.sampled, self.sample = self.now, self.light()
            if not self.raw:
                self.auto.pause()
                self.now += ab.IDLE
                continue
            lux = None
            if self.now - self.seen >= ab.CHECK - ab.TICK / 2:
                lux, self.seen = self.sample, self.now
            level = self.auto.step(self.now, self.raw, lux)
            if level is not None:
                self.raw = level
                self.writes.append((self.now, level))
            self.now += ab.TICK if self.auto.busy else ab.CHECK
        return self

    def settle(self):
        return self.run(30)


def reach(room, level):
    """Seconds until the backlight has this level"""
    start = room.now
    while room.raw != level:
        room.run(0.03)
        if room.now - start > 60:
            raise AssertionError(f"stays at {room.raw}, not {level}")
    return room.now - start


class CurveTest(unittest.TestCase):
    def test_default(self):
        curve = ab.Curve()
        for lux, level in ab.DEFAULT:
            self.assertAlmostEqual(curve.at(ab.decades(lux)), level)
        self.assertEqual(curve.at(ab.decades(100000)), 100)

    def test_any_corrections_keep_the_order_and_the_point(self):
        rand = random.Random(1)
        for _ in range(300):
            curve = ab.Curve()
            for _ in range(rand.randint(1, 12)):
                x, level = ab.decades(rand.choice((0, 1, 2, 8, 30, 90, 700, 5000, 60000))), rand.uniform(0, 110)
                curve.correct(x, level)
                self.assertAlmostEqual(curve.at(x), min(100, max(1, level)), delta=0.02)
                self.assertEqual(curve.levels, sorted(curve.levels))
                self.assertGreaterEqual(curve.levels[0], 1)
                self.assertLessEqual(curve.levels[-1], 100)

    def test_a_wish_at_night_does_not_change_the_day(self):
        curve = ab.Curve()
        curve.correct(ab.decades(0), 1)
        self.assertEqual(curve.at(ab.decades(0)), 1)
        self.assertEqual(curve.at(ab.decades(1000)), 78)
        self.assertGreater(curve.at(ab.decades(10)), 25)

    def test_a_wish_in_a_room_leaves_the_night_readable(self):
        curve = ab.Curve()
        curve.correct(ab.decades(100), 30)
        self.assertGreater(curve.at(ab.decades(0)), 4)
        curve = ab.Curve()
        curve.correct(ab.decades(30), 80)
        self.assertLess(curve.at(ab.decades(0)), 9)


class RulesTest(unittest.TestCase):
    def test_steady_light_is_quiet(self):
        room = Room().settle()
        self.assertEqual(room.raw, 41)
        self.assertEqual(room.writes, [])

    def test_noise_is_quiet(self):
        rand = random.Random(2)
        for middle in (0, 1, 2, 5, 30, 400, 3000):
            room = Room(lambda _, m=middle: m * rand.uniform(0.8, 1.25) + rand.choice((0, 0, 1))).settle()
            room.writes.clear()
            room.run(1800)
            self.assertEqual(room.writes, [], f"{middle} lux")

    def test_brighter_soon_and_darker_late(self):
        room = Room().settle()
        room.lux = 1000
        up = reach(room, 78)
        room.settle()
        room.lux = 30
        down = reach(room, 41)
        self.assertLess(up, 6)
        self.assertGreater(down, 6)
        self.assertLess(down, 14)

    def test_fades_go_one_way_in_small_steps(self):
        for top in (100, 400, 4095):
            room = Room(raw=round(0.41 * top), top=top).settle()
            for lux in (3000, 0, 300, 5, 20000):
                room.writes.clear()
                start = room.raw
                room.lux = lux
                room.settle()
                levels = [start] + [level for _, level in room.writes]
                steps = [b - a for a, b in zip(levels, levels[1:])]
                self.assertTrue(steps and (all(s > 0 for s in steps) or all(s < 0 for s in steps)), steps)
                self.assertLessEqual(max(map(abs, steps)), max(1, math.ceil(0.0043 * top)) + (top > 100), (top, lux))

    def speeds(self, room, seconds):
        """The place of the fade in percent for each 0.1 s, and the largest change of speed in between"""
        places = []
        for _ in range(int(seconds * 10)):
            room.run(0.1)
            places.append(100 * room.raw / room.top)
        speeds = [10 * (b - a) for a, b in zip(places, places[1:])]
        return places, max(abs(b - a) for a, b in zip(speeds, speeds[1:]))

    def test_light_that_goes_on_changing_gives_one_movement(self):
        # A walk to a window: 30 to 3000 lux in 6 s, and back in 10 s
        room = Room(lambda t: 30 * 100 ** min(1, max(0, (t - 40) / 6)), 164, 400).run(40)
        room.writes.clear()
        places, jerk = self.speeds(room, 20)
        # The last bit can be too small a change to follow
        self.assertAlmostEqual(places[-1], 90, delta=6)
        self.assertEqual(places, sorted(places))
        self.assertLess(jerk, 8)
        room = Room(lambda t: 3000 / 100 ** min(1, max(0, (t - 40) / 10)), 360, 400).run(40)
        places, jerk = self.speeds(room, 30)
        self.assertAlmostEqual(places[-1], 41, delta=2.5)
        self.assertEqual(places, sorted(places, reverse=True))
        self.assertLess(jerk, 6)

    def test_a_turn_in_a_fade_is_smooth(self):
        room = Room(lambda t: 30 if t < 40 else 2 if t < 48 else 300, 164, 400).run(40)
        places, jerk = self.speeds(room, 30)
        self.assertLess(min(places), 38)
        self.assertAlmostEqual(places[-1], 66, delta=1)
        self.assertLessEqual(max(places), 66.5)
        self.assertLess(jerk, 10)

    def test_a_flash_in_a_fade_does_nothing(self):
        room = Room(lambda t: 30 if t < 40 else 20000 if 42 <= t < 42.9 else 300, 164, 400).run(80)
        self.assertLessEqual(max(level for _, level in room.writes), 266)

    def test_a_short_shadow_or_flash_does_nothing(self):
        room = Room(lambda t: 1 if 30 <= t < 33.5 else 2000 if 50 <= t < 50.9 else 30).run(80)
        self.assertEqual(room.writes, [])

    def test_a_lamp_that_goes_on_and_off_does_not_pump(self):
        room = Room(lambda t: 30 if int(t / 3) % 2 else 200).settle()
        room.writes.clear()
        room.run(600)
        self.assertEqual(room.writes, [])

    def test_the_light_of_the_screen_does_not_drive_it(self):
        for lux in (0, 1, 3, 10, 30):
            for raw in (1, 41, 100):
                for glow in (2, 10):
                    room = Room(lux, raw, glow=glow).run(120)
                    room.writes.clear()
                    room.run(1800)
                    self.assertEqual(room.writes, [], f"{lux} lux, from {raw}, glow {glow}")


class UserTest(unittest.TestCase):
    def test_the_slider_wins_and_is_remembered(self):
        room = Room().settle()
        room.raw = 25
        room.settle()
        self.assertEqual((room.raw, room.auto.learned, room.writes), (25, True, []))
        room.lux = 1000
        room.settle()
        self.assertGreater(room.raw, 60)
        room.lux = 30
        room.settle()
        self.assertAlmostEqual(room.raw, 25, delta=1)

    def test_one_step_counts(self):
        room = Room().settle()
        room.lux = 1000
        room.settle()
        room.raw -= 1
        room.settle()
        self.assertTrue(room.auto.learned)

    def test_a_drag_is_learned_once_at_its_end(self):
        room = Room().settle()
        for level in (45, 52, 60, 71, 66):
            room.raw = level
            room.run(0.7)
            self.assertFalse(room.auto.learned)
        room.settle()
        self.assertEqual(room.raw, 66)
        self.assertAlmostEqual(room.auto.curve.at(ab.decades(30)), 66)

    def test_the_slider_stops_a_fade(self):
        room = Room().settle()
        room.lux = 0
        while len(room.writes) < 5:
            room.run(0.03)
        room.writes.clear()
        room.raw = 70
        room.settle()
        self.assertEqual((room.raw, room.writes), (70, []))

    def test_slider_to_both_ends(self):
        for raw in (1, 100):
            room = Room().settle()
            room.raw = raw
            room.run(120)
            self.assertEqual(room.raw, raw)


class PauseTest(unittest.TestCase):
    def test_a_dark_screen_stays_dark(self):
        room = Room().settle()
        room.lux = 3000
        while len(room.writes) < 5:
            room.run(0.03)
        before = room.raw
        room.raw = 0
        room.writes.clear()
        room.run(600)
        self.assertEqual((room.raw, room.writes), (0, []))
        room.raw = before
        self.assertLess(reach(room, 90), 8)
        self.assertFalse(room.auto.learned)

    def test_an_opened_cover_does_not_make_it_dark_first(self):
        for period in (1.0, 5.0):
            room = Room(period=period).settle()
            room.lux, room.raw = 0, 0
            room.run(60)
            room.lux, room.raw = 30, 41
            room.sampled, room.sample = room.now, 0     # the last value from under the cover
            room.writes.clear()
            room.settle()
            self.assertEqual(room.writes, [], period)

    def test_first_start_takes_the_level_of_the_light(self):
        room = Room(raw=90)
        self.assertLess(reach(room, 41), 12)
        self.assertFalse(room.auto.learned)


class FileTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.old = ab.CONF, ab.CURVE
        ab.CONF = os.path.join(self.dir.name, "auto-brightness")
        ab.CURVE = ab.CONF + "-curve"

    def tearDown(self):
        ab.CONF, ab.CURVE = self.old
        self.dir.cleanup()

    def put(self, path, text):
        with open(path, "w") as f:
            f.write(text)

    def test_round_trip(self):
        curve = ab.Curve()
        curve.correct(ab.decades(28), 20.123)
        ab.save(curve)
        for a, b in zip(ab.load().levels, curve.levels):
            self.assertAlmostEqual(a, b, places=2)

    def test_nothing_or_nonsense_is_the_default(self):
        self.assertEqual(ab.load().levels, ab.Curve().levels)
        self.put(ab.CONF, "0\n")
        for text in ("", "{", "[]", '{"levels": 3}', '{"levels": [1, 2]}', '{"levels": [NaN,1,2,3,4,5,6,7,8,9]}',
                     json.dumps({"levels": [9] * 9 + [5]}), json.dumps({"levels": [0] * 10})):
            self.put(ab.CURVE, text)
            self.assertEqual(ab.load().levels, ab.Curve().levels, text)

    def test_an_old_offset_is_taken_over(self):
        self.put(ab.CONF, "-0.2\n")
        self.assertAlmostEqual(ab.load().at(ab.decades(100)), 54 - 17)


if __name__ == "__main__":
    unittest.main()
