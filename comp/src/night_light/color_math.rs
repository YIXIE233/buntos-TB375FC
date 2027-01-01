// SPDX-FileCopyrightText: 2020 Kenny Levinsen
// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: MIT

//! Sunrise, sunset and the colour of a white with fewer kelvin. From color_math.c of wlsunset 0.3.0
//! (https://git.sr.ht/~kennylevinsen/wlsunset), with two repairs:
//! - The hour angle divides by cos(latitude) * cos(declination), as the formula of NOAA does. wlsunset multiplies by
//!   the second one.
//! - Between 2500 and 4000 K the two curves are mixed. In wlsunset a division of whole numbers leaves the second out.

use std::f64::consts::PI;

/// The upper edge of the sun is at the horizon, with the refraction of the air
const SUNSET: f64 = 90.833;
const DAY: f64 = 86_400.0;

/// White on a screen. At this temperature nothing changes
const NEUTRAL: u32 = 6500;

/// The sun on one day at one place
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sun {
    /// Sunrise and sunset in seconds since 1970
    Times(i64, i64),
    /// It does not go down (summer near the pole)
    Up,
    /// It does not come up (winter near the pole)
    Down,
}

/// The sun on the day that is `day` days after 1970-01-01, counted at the longitude of the place
pub fn sun(day: i64, latitude: f64, longitude: f64) -> Sun {
    // https://gml.noaa.gov/grad/solcalc/solareqns.PDF
    let orbit = 2.0 * PI * ((day - 10_957) as f64 / 365.2425).rem_euclid(1.0);
    let minutes = 229.18
        * (0.000075 + 0.001868 * orbit.cos()
            - 0.032077 * orbit.sin()
            - 0.014615 * (2.0 * orbit).cos()
            - 0.040849 * (2.0 * orbit).sin());
    let declination = 0.006918 - 0.399912 * orbit.cos() + 0.070257 * orbit.sin()
        - 0.006758 * (2.0 * orbit).cos()
        + 0.000907 * (2.0 * orbit).sin()
        - 0.002697 * (3.0 * orbit).cos()
        + 0.00148 * (3.0 * orbit).sin();
    let latitude = latitude.clamp(-89.8, 89.8).to_radians();
    let angle = SUNSET.to_radians().cos() / (latitude.cos() * declination.cos())
        - latitude.tan() * declination.tan();
    if angle >= 1.0 {
        return Sun::Down;
    }
    if angle <= -1.0 {
        return Sun::Up;
    }
    let half = angle.acos().to_degrees() * 240.0;
    let noon = day as f64 * DAY + DAY / 2.0 - longitude * 240.0 - minutes * 60.0;
    Sun::Times((noon - half).round() as i64, (noon + half).round() as i64)
}

/// Daylight. Only right from 4000 K, but usable a bit below
fn illuminant_d(kelvin: f64) -> (f64, f64) {
    // https://en.wikipedia.org/wiki/Standard_illuminant#Illuminant_series_D
    let x = 0.244063 + 0.09911e3 / kelvin + 2.9678e6 / kelvin.powi(2) - 4.6070e9 / kelvin.powi(3);
    (x, -3.0 * x * x + 2.870 * x - 0.275)
}

/// A black body that glows, from 2222 to 4000 K
fn planckian_locus(kelvin: f64) -> (f64, f64) {
    // https://en.wikipedia.org/wiki/Planckian_locus#Approximation
    let x = -0.2661239e9 / kelvin.powi(3) - 0.2343589e6 / kelvin.powi(2)
        + 0.8776956e3 / kelvin
        + 0.179910;
    let y = -0.9549476 * x.powi(3) - 1.37418593 * x * x + 2.09137015 * x - 0.16748867;
    (x, y)
}

/// What red, green and blue of a pixel are multiplied with, so that white has `kelvin` (2500 or more). The largest is 1
pub fn white_point(kelvin: u32) -> [f64; 3] {
    if kelvin >= NEUTRAL {
        return [1.0; 3];
    }
    let kelvin = f64::from(kelvin.max(2500));
    let (x, y) = if kelvin >= 4000.0 {
        illuminant_d(kelvin)
    } else {
        let (day, glow) = (illuminant_d(kelvin), planckian_locus(kelvin));
        let share = ((PI * (4000.0 - kelvin) / 1500.0).cos() + 1.0) / 2.0;
        let mix = |day: f64, glow: f64| day * share + glow * (1.0 - share);
        (mix(day.0, glow.0), mix(day.1, glow.1))
    };
    let z = 1.0 - x - y;
    let gamma = |value: f64| {
        let value = value.clamp(0.0, 1.0);
        if value <= 0.0031308 {
            12.92 * value
        } else {
            (1.055 * value).powf(1.0 / 2.2) - 0.055
        }
    };
    // http://www.brucelindbloom.com/index.html?Eqn_RGB_XYZ_Matrix.html
    let rgb = [
        gamma(3.2404542 * x - 1.5371385 * y - 0.4985314 * z),
        gamma(-0.9692660 * x + 1.8760108 * y + 0.0415560 * z),
        gamma(0.0556434 * x - 0.2040259 * y + 1.0572252 * z),
    ];
    let largest = rgb.iter().copied().fold(f64::MIN, f64::max);
    rgb.map(|value| (value / largest).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Days after 1970-01-01
    const JAN_1_2027: i64 = 20_819;
    const JUN_21_2027: i64 = JAN_1_2027 + 171;

    fn minutes(seconds: i64, offset: i64) -> i64 {
        (seconds + offset * 3600).rem_euclid(86_400) / 60
    }

    #[test]
    fn the_sun_is_right_to_a_few_minutes() {
        let near = |seconds: i64, offset: i64, hour: i64, minute: i64| {
            let off = (minutes(seconds, offset) - hour * 60 - minute).abs();
            assert!(
                off <= 4,
                "{} instead of {hour}:{minute}",
                minutes(seconds, offset)
            );
        };
        // Hobart, summer time (+11)
        let Sun::Times(rise, set) = sun(JAN_1_2027, -42.883, 147.317) else {
            panic!("no sunset in Hobart")
        };
        near(rise, 11, 5, 36);
        near(set, 11, 20, 52);
        // The sunrise is on the evening before in UTC, but on this day in Hobart
        assert_eq!((rise + 11 * 3600) / 86_400, JAN_1_2027);
        // London in summer (+1)
        let Sun::Times(rise, set) = sun(JUN_21_2027, 51.508, -0.125) else {
            panic!("no sunset in London")
        };
        near(rise, 1, 4, 43);
        near(set, 1, 21, 21);
    }

    #[test]
    fn near_the_poles_the_sun_stays_up_or_down() {
        assert_eq!(sun(JUN_21_2027, 69.65, 18.96), Sun::Up);
        assert_eq!(sun(JAN_1_2027, 69.65, 18.96), Sun::Down);
        assert_eq!(sun(JAN_1_2027, -90.0, 0.0), Sun::Up);
    }

    #[test]
    fn fewer_kelvin_take_blue_then_green_and_never_red() {
        assert_eq!(white_point(6500), [1.0; 3]);
        let mut last = [1.0; 3];
        // Above, green is a hair over red
        for kelvin in (2500..=6400).rev().step_by(50) {
            let [r, g, b] = white_point(kelvin);
            // The white of sRGB has 6504 K
            assert!(r > 0.999, "{kelvin}: {r}");
            assert!(b < g && g < r, "{kelvin}: {g} {b}");
            assert!(g <= last[1] + 1e-9 && b <= last[2] + 1e-9, "{kelvin}");
            // No step that the eye sees where one formula ends and the next begins
            if kelvin < 6400 {
                assert!(last[1] - g < 0.02 && last[2] - b < 0.03, "{kelvin}");
            }
            last = [r, g, b];
        }
    }
}
