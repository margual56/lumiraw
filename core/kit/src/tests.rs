#[cfg(test)]
mod tests {
    use crate::*;

    /// numpy's percentile interpolates linearly between order statistics; a
    /// naive "nearest rank" would move every black point and noise floor.
    #[test]
    fn percentile_matches_numpy() {
        let a = [0.0f32, 1.0, 2.0, 3.0, 4.0];
        for (q, want) in [(0.0, 0.0), (8.0, 0.32), (25.0, 1.0), (50.0, 2.0), (80.0, 3.2),
                          (100.0, 4.0)] {
            assert!((percentile(&a, q) - want).abs() < 1e-5, "q={} got {}", q, percentile(&a, q));
        }
    }

    /// Pillow scales the triangle filter by the downscale factor, so a plain
    /// 2x2 bilinear tap would alias.
    #[test]
    fn resize_matches_pillow() {
        let mut p = Plane::new(8, 8);
        for i in 0..64 {
            p.d[i] = i as f32;
        }
        let out = resize_plane(&p, 3, 3);
        let want = [9.947369, 12.342100, 14.736840,
                    29.105261, 31.500000, 33.894741,
                    48.263161, 50.657902, 53.052631];
        for (got, want) in out.d.iter().zip(want.iter()) {
            assert!((got - want).abs() < 1e-3, "got {:?} want {:?}", out.d, want);
        }
    }

    #[test]
    fn oklab_matches_reference() {
        let (l, a, b) = rgb_to_oklab_px(0.2, 0.5, 0.8);
        assert!((l - 0.766887).abs() < 1e-5);
        assert!((a + 0.046271).abs() < 1e-5);
        assert!((b + 0.077996).abs() < 1e-5);
        let (r, g, bb) = oklab_to_rgb_px(l, a, b);
        assert!((r - 0.2).abs() < 1e-4 && (g - 0.5).abs() < 1e-4 && (bb - 0.8).abs() < 1e-4);
    }

    #[test]
    fn box_blur_normalises_at_the_border() {
        let mut p = Plane::filled(9, 9, 1.0);
        let out = box_blur(&p, 2);
        for v in out.d.iter() {
            assert!((v - 1.0).abs() < 1e-6, "border not normalised: {}", v);
        }
        p.d[40] = 10.0;
        let out = box_blur(&p, 1);
        assert!(out.at(4, 4) > 1.0);
    }
}

#[cfg(test)]
mod fast_tests {
    use crate::*;

    /// The fast versions stand in for the exact ones everywhere, so they are
    /// held to them here, over the whole range each one is used on.
    #[test]
    fn fast_cbrt_is_float_precise() {
        let mut worst = 0f32;
        for i in -20000..=20000 {
            let x = i as f32 / 997.0 * 3.3;
            if x == 0.0 { continue; }
            worst = worst.max(((cbrt(x) - x.cbrt()) / x.cbrt()).abs());
        }
        for x in [1e-12f32, 1e-6, 0.0031, 7.0, 1e6] {
            worst = worst.max(((cbrt(x) - x.cbrt()) / x.cbrt()).abs());
        }
        assert!(worst < 1e-6, "cbrt relative error {worst}");
        assert_eq!(cbrt(0.0), 0.0);
    }

    #[test]
    fn fast_log2_and_exp2_are_within_a_millionth() {
        let (mut lg, mut ex) = (0f32, 0f32);
        for i in 1..=400_000 {
            let x = i as f32 / 40_000.0;   // 2.5e-5 .. 10
            lg = lg.max((fast_log2(x) - x.log2()).abs());
            let e = (i as f32 - 200_000.0) / 10_000.0;   // -20 .. 20
            ex = ex.max(((fast_exp2(e) - e.exp2()) / e.exp2()).abs());
        }
        assert!(lg < 2e-6, "log2 error {lg}");
        assert!(ex < 2e-6, "exp2 relative error {ex}");
    }

    #[test]
    fn fast_atan2_is_within_a_ten_thousandth() {
        let mut worst = 0f32;
        for i in 0..3600 {
            let angle = (i as f32 / 10.0).to_radians() - std::f32::consts::PI;
            for r in [1e-4f32, 0.05, 1.0, 30.0] {
                let (y, x) = (angle.sin() * r, angle.cos() * r);
                let mut d = (fast_atan2(y, x) - y.atan2(x)).abs();
                if d > std::f32::consts::PI { d = std::f32::consts::TAU - d; }
                worst = worst.max(d);
            }
        }
        assert!(worst < 1e-4, "atan2 error {worst} rad");
    }

    /// Below what a 16-bit export can hold, 1/65535, with room to spare.
    #[test]
    fn transfer_tables_match_the_curves() {
        let (mut enc, mut dec) = (0f32, 0f32);
        for i in 0..=200_000 {
            let x = i as f32 / 200_000.0;
            enc = enc.max((srgb_encode_scalar(x) - srgb_encode_exact(x)).abs());
            dec = dec.max((srgb_decode_scalar(x) - srgb_decode_exact(x)).abs());
        }
        assert!(enc < 2e-6, "encode error {enc}");
        assert!(dec < 2e-6, "decode error {dec}");
    }

    /// The rewritten blur against the definition: the mean of every pixel
    /// within r, cut short at the edges, at every position including them.
    #[test]
    fn box_blur_is_the_windowed_mean() {
        let (w, h) = (37usize, 23usize);
        let mut p = Plane::new(w, h);
        for (i, v) in p.d.iter_mut().enumerate() {
            *v = ((i * 7919) % 101) as f32 / 101.0;
        }
        for r in [1usize, 2, 5, 30] {
            let got = box_blur(&p, r);
            for y in 0..h {
                for x in 0..w {
                    let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(w));
                    let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
                    let mut s = 0.0f64;
                    for yy in y0..y1 { for xx in x0..x1 { s += p.d[yy * w + xx] as f64; } }
                    let want = (s / ((x1 - x0) * (y1 - y0)) as f64) as f32;
                    assert!((got.d[y * w + x] - want).abs() < 1e-5, "r={r} at {x},{y}");
                }
            }
        }
    }
}

#[cfg(test)]
mod matrix_tests {
    use crate::*;

    /// Grey card maths can only catch a wrong constant by luck; this holds
    /// the product to the two published matrices it is made of.
    #[test]
    fn the_cone_matrix_is_bradford_over_srgb() {
        let bradford = Matrix3([[0.8951f32, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367],
                                [0.0389, -0.0685, 1.0296]]);
        let product = bradford.mul(&SRGB_TO_XYZ);
        for i in 0..3 {
            for j in 0..3 {
                assert!((product[i][j] - SRGB_TO_BRADFORD[i][j]).abs() < 1e-5, "[{i}][{j}]");
            }
        }
    }

    #[test]
    fn inverse_undoes_and_refuses_the_singular() {
        let m = Mat3d::IDENTITY.mul(&Matrix3([[2.0, 1.0, 0.0], [0.0, 1.0, 3.0], [1.0, 0.0, 1.0]]));
        let back = m.mul(&m.inverse(1e-12).unwrap());
        for i in 0..3 { for j in 0..3 {
            assert!((back[i][j] - if i == j { 1.0 } else { 0.0 }).abs() < 1e-12);
        } }
        assert!(Mat3::ZERO.inverse(1e-9).is_none());
    }

    #[test]
    fn adaptation_takes_white_to_neutral() {
        let white = [1.2f32, 1.0, 0.7];
        let out = bradford_adaptation(white).apply(white);
        for v in out { assert!((v - 1.0).abs() < 1e-5, "{out:?}"); }
    }
}

#[cfg(test)]
mod gamut_tests {
    use crate::*;
    use crate::color::gamut_fold;

    /// A grade goes on past white without a step, keeps the light's own ratios
    /// there, and leaves what is outside sRGB outside it.
    #[test]
    fn a_grade_past_white_is_white_s_own() {
        let f = |v: [f32; 3]| v.map(|x| x * x * 0.9);
        let (under, over) = (Range::Hdr.graded([0.999; 3], f)[0], Range::Hdr.graded([1.001; 3], f)[0]);
        assert!((over - under).abs() < 0.005, "{under} then {over}");
        assert_eq!(Range::Hdr.graded([2.0, 1.0, 0.0], f), [1.8, 0.45, 0.0]);
        assert_eq!(Range::Hdr.graded([0.5, 0.2, -0.1], |v| v), [0.5, 0.2, -0.1]);
    }

    #[test]
    fn pq_puts_light_where_the_standard_does() {
        // BT.2408: reference white, 203 nits, is at 58 %; 1000 nits is at 75 %.
        for (v, want) in [(1.0, 0.5807), (HDR_PEAK, 0.7518), (10_000.0 / HDR_WHITE_NITS, 1.0)] {
            assert!((pq_encode_exact(v) - want).abs() < 1e-3, "{v}");
        }
        for i in 0..=100_000 {
            let v = HDR_PEAK * (i as f32 / 100_000.0).powi(3);
            let off = (pq_encode_scalar(v) - pq_encode_exact(v)).abs();
            assert!(off < 1.0 / 65535.0, "{v}: {off}");
        }
    }

    #[test]
    fn the_wide_gamuts_keep_white_and_come_back() {
        for m in [&SRGB_TO_P3, &SRGB_TO_BT2020, &P3_TO_SRGB] {
            assert!(m.apply([1.0; 3]).iter().all(|v| (v - 1.0).abs() < 2e-6), "{m:?}");
        }
        let px = [0.7, 0.2, 0.05];
        let back = P3_TO_SRGB.apply(SRGB_TO_P3.apply(px));
        assert!((0..3).all(|c| (px[c] - back[c]).abs() < 1e-5), "{back:?}");
    }

    /// Out-of-gamut colours lose chroma at constant lightness rather than
    /// being clipped per channel, which is what keeps gradients and hue.
    #[test]
    fn to_gamut_preserves_lightness_and_hue() {
        let l = Plane::filled(1, 1, 0.6);
        let a = Plane::filled(1, 1, 0.35); // far outside sRGB
        let b = Plane::filled(1, 1, 0.05);
        let img = to_gamut(&l, &a, &b);
        let (gl, ga, gb) = rgb_to_oklab_px(img.d[0], img.d[1], img.d[2]);
        assert!((gl - 0.6).abs() < 0.02, "lightness moved: {}", gl);
        let hue_in = (0.05f32).atan2(0.35);
        let hue_out = gb.atan2(ga);
        assert!((hue_in - hue_out).abs() < 0.05, "hue moved: {} -> {}", hue_in, hue_out);
        assert!(img.d.iter().all(|v| *v >= 0.0 && *v <= 1.0));
    }

    /// The knee has to keep what the hard stop threw away.
    #[test]
    fn to_gamut_keeps_gradation_beyond_the_edge() {
        let chroma_out = |c: f32| -> f32 {
            let l = Plane::filled(1, 1, 0.6);
            let a = Plane::filled(1, 1, c);
            let b = Plane::filled(1, 1, 0.3 * c);
            let img = to_gamut(&l, &a, &b);
            let (_, ga, gb) = rgb_to_oklab_px(img.d[0], img.d[1], img.d[2]);
            ga.hypot(gb)
        };
        let (near, far, farther) = (chroma_out(0.25), chroma_out(0.27), chroma_out(0.29));
        assert!(near < far && far < farther,
                "out-of-gamut chroma was flattened: {near} {far} {farther}");
        let quiet = chroma_out(0.05);
        assert!((quiet - 0.05f32.hypot(0.015)).abs() < 1e-3, "an ordinary colour moved: {quiet}");
    }

    /// The fold is continuous at the knee, never decreasing, lands the limit
    /// on the boundary, and never pushes anything past it.
    #[test]
    fn the_gamut_fold_is_well_behaved() {
        assert!((gamut_fold(GAMUT_KNEE + 1e-4) - GAMUT_KNEE).abs() < 1e-3);
        assert!((gamut_fold(GAMUT_LIMIT) - 1.0).abs() < 1e-4, "{}", gamut_fold(GAMUT_LIMIT));
        let mut previous = 0.0;
        for i in 0..=200 {
            let r = i as f32 / 100.0;
            let f = gamut_fold(r);
            assert!(f >= previous - 1e-6 && f <= r + 1e-6, "fold misbehaved at {r}: {f}");
            if r <= GAMUT_LIMIT {
                assert!(f <= 1.0 + 1e-5, "fold overshot at {r}: {f}");
            }
            previous = f;
        }
    }

    /// The Lanczos weights from symmetry are the kernel's own.
    #[test]
    fn lanczos_weights_are_the_kernel() {
        use std::f32::consts::PI;
        let k = |d: f32| if d.abs() < 1e-6 { 1.0 } else { 3.0 * (PI * d).sin() * (PI * d / 3.0).sin() / (PI * PI * d * d) };
        assert_eq!(crate::filter::lanczos3_weights_for_test(1.0), [0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        for t in [0.1f32, 0.25, 0.5, 0.8, 0.999] {
            let direct: Vec<f32> = (-2..=3).map(|i| k(t - i as f32)).collect();
            let sum: f32 = direct.iter().sum();
            let got = crate::filter::lanczos3_weights_for_test(t);
            for i in 0..6 {
                assert!((got[i] - direct[i] / sum).abs() < 1e-5, "t {t}: {got:?} against {direct:?}");
            }
        }
    }

    /// Half a pixel over, a fine pattern comes out as it is, where bilinear
    /// sampling averages its neighbours together, and never past its pixels.
    #[test]
    fn lanczos_keeps_detail_between_pixels() {
        let wave = |x: f32| 0.5 + 0.3 * (x * std::f32::consts::TAU / 5.0).sin();
        let mut img = Image::new(40, 8);
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            *px = [wave((i % 40) as f32); 3];
        }
        let error = |f: &dyn Fn(f32) -> f32| -> f32 {
            (10..30).map(|x| (f(x as f32 + 0.5) - wave(x as f32 + 0.5)).abs()).sum::<f32>() / 20.0
        };
        let sharp = error(&|x| sample_lanczos(&img, [0], x, 4.0)[0]);
        let soft = error(&|x| sample_bilinear_rgb(&img, x, 4.0)[0]);
        assert!(sharp < soft * 0.5, "Lanczos off by {sharp}, bilinear by {soft}");
        let near = |x: f32| [wave(x.floor()), wave(x.floor() + 1.0)];
        for x in 10..30 {
            let (v, [a, b]) = (sample_lanczos(&img, [0], x as f32 + 0.5, 4.0)[0], near(x as f32 + 0.5));
            assert!(v >= a.min(b) - 1e-6 && v <= a.max(b) + 1e-6, "{v} past {a} and {b}");
        }
        assert_eq!(sample_lanczos(&img, [0, 1, 2], 3.0, 5.0), img.px()[5 * 40 + 3]);
    }
}
