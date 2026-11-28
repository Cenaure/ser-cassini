//! WGS84 ↔ UTM (transverse Mercator, Snyder's series; mm-level inside a zone).
//! The detector works in the UTM zone of the AOI centroid (spec §3).

const A: f64 = 6_378_137.0;
const F: f64 = 1.0 / 298.257_223_563;
const K0: f64 = 0.9996;
const E2: f64 = F * (2.0 - F);
const EP2: f64 = E2 / (1.0 - E2);
const FALSE_EASTING: f64 = 500_000.0;
const FALSE_NORTHING_SOUTH: f64 = 10_000_000.0;

#[derive(Clone, Copy, Debug)]
pub struct Utm {
    pub zone: u8,
    pub north: bool,
    lon0: f64,
}

/// Meridian arc length from the equator to latitude `phi` (radians).
fn meridian(phi: f64) -> f64 {
    let (e4, e6) = (E2 * E2, E2 * E2 * E2);
    A * ((1.0 - E2 / 4.0 - 3.0 * e4 / 64.0 - 5.0 * e6 / 256.0) * phi
        - (3.0 * E2 / 8.0 + 3.0 * e4 / 32.0 + 45.0 * e6 / 1024.0) * (2.0 * phi).sin()
        + (15.0 * e4 / 256.0 + 45.0 * e6 / 1024.0) * (4.0 * phi).sin()
        - (35.0 * e6 / 3072.0) * (6.0 * phi).sin())
}

impl Utm {
    /// Zone containing (lon, lat).
    pub fn for_lonlat(lon: f64, lat: f64) -> Self {
        let zone = (((lon + 180.0) / 6.0).floor() as i32 + 1).clamp(1, 60) as u8;
        Self { zone, north: lat >= 0.0, lon0: (zone as f64 - 1.0) * 6.0 - 180.0 + 3.0 }
    }

    pub fn epsg(&self) -> u32 {
        if self.north { 32600 + self.zone as u32 } else { 32700 + self.zone as u32 }
    }

    /// (lon, lat) degrees → (easting, northing) metres.
    pub fn forward(&self, lon: f64, lat: f64) -> [f64; 2] {
        let phi = lat.to_radians();
        let (s, c) = phi.sin_cos();
        let n = A / (1.0 - E2 * s * s).sqrt();
        let t = (s / c).powi(2);
        let cc = EP2 * c * c;
        let a = c * (lon - self.lon0).to_radians();
        let x = K0 * n
            * (a + (1.0 - t + cc) * a.powi(3) / 6.0
                + (5.0 - 18.0 * t + t * t + 72.0 * cc - 58.0 * EP2) * a.powi(5) / 120.0)
            + FALSE_EASTING;
        let mut y = K0
            * (meridian(phi)
                + n * (s / c)
                    * (a * a / 2.0
                        + (5.0 - t + 9.0 * cc + 4.0 * cc * cc) * a.powi(4) / 24.0
                        + (61.0 - 58.0 * t + t * t + 600.0 * cc - 330.0 * EP2) * a.powi(6) / 720.0));
        if !self.north {
            y += FALSE_NORTHING_SOUTH;
        }
        [x, y]
    }

    /// (easting, northing) metres → (lon, lat) degrees.
    pub fn inverse(&self, x: f64, y: f64) -> [f64; 2] {
        let y = if self.north { y } else { y - FALSE_NORTHING_SOUTH };
        let (e4, e6) = (E2 * E2, E2 * E2 * E2);
        let mu = y / K0 / (A * (1.0 - E2 / 4.0 - 3.0 * e4 / 64.0 - 5.0 * e6 / 256.0));
        let e1 = (1.0 - (1.0 - E2).sqrt()) / (1.0 + (1.0 - E2).sqrt());
        let phi1 = mu
            + (3.0 * e1 / 2.0 - 27.0 * e1.powi(3) / 32.0) * (2.0 * mu).sin()
            + (21.0 * e1 * e1 / 16.0 - 55.0 * e1.powi(4) / 32.0) * (4.0 * mu).sin()
            + (151.0 * e1.powi(3) / 96.0) * (6.0 * mu).sin()
            + (1097.0 * e1.powi(4) / 512.0) * (8.0 * mu).sin();
        let (s, c) = phi1.sin_cos();
        let c1 = EP2 * c * c;
        let t1 = (s / c).powi(2);
        let n1 = A / (1.0 - E2 * s * s).sqrt();
        let r1 = A * (1.0 - E2) / (1.0 - E2 * s * s).powf(1.5);
        let d = (x - FALSE_EASTING) / (n1 * K0);
        let phi = phi1
            - (n1 * (s / c) / r1)
                * (d * d / 2.0
                    - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * EP2) * d.powi(4) / 24.0
                    + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * EP2 - 3.0 * c1 * c1)
                        * d.powi(6)
                        / 720.0);
        let lon = self.lon0.to_radians()
            + (d - (1.0 + 2.0 * t1 + c1) * d.powi(3) / 6.0
                + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * EP2 + 24.0 * t1 * t1) * d.powi(5)
                    / 120.0)
                / c;
        [lon.to_degrees(), phi.to_degrees()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prague_round_trip() {
        let u = Utm::for_lonlat(14.42, 50.08);
        assert_eq!(u.epsg(), 32633);
        let [x, y] = u.forward(14.42, 50.08);
        // Reference from PROJ (EPSG:4326 → 32633): 458 502.237 E, 5 547 686.620 N.
        assert!((x - 458_502.237).abs() < 0.01 && (y - 5_547_686.620).abs() < 0.01, "{x} {y}");
        let [lon, lat] = u.inverse(x, y);
        assert!((lon - 14.42).abs() < 1e-8 && (lat - 50.08).abs() < 1e-8);
    }
}
