#[cfg(test)]
mod delta_frame_tests {
    use crate::{
        egui,
        egui::{
            Color32, Pos2, Rect,
            epaint::{ClippedPrimitive, Mesh, Primitive, Vertex},
        },
        native_host::{Snapshot, changed_areas},
        native_raster::Raster,
    };

    fn quad_mesh(x: f32, y: f32, w: f32, h: f32, color: Color32) -> Mesh {
        let mut m = Mesh::default();
        for (px, py, u, v) in [
            (x, y, 0.0f32, 0.0f32),
            (x + w, y, 1.0, 0.0),
            (x, y + h, 0.0, 1.0),
            (x + w, y + h, 1.0, 1.0),
        ] {
            m.vertices.push(Vertex {
                pos: Pos2::new(px, py),
                uv: Pos2::new(u, v),
                color,
            });
        }
        m.indices.extend_from_slice(&[0, 1, 2, 2, 1, 3]);
        m
    }

    fn scene(meshes: Vec<Mesh>) -> Vec<ClippedPrimitive> {
        meshes
            .into_iter()
            .map(|mesh| ClippedPrimitive {
                clip_rect: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(2000.0, 2000.0)),
                primitive: Primitive::Mesh(mesh),
            })
            .collect()
    }

    fn snap(prims: Vec<ClippedPrimitive>) -> Snapshot {
        Snapshot {
            width: 2000,
            height: 2000,
            ppp: 1.0,
            prims,
        }
    }

    #[test]
    fn identical_scene_needs_no_pixels() {
        let a = scene(vec![quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE)]);
        let areas = changed_areas(&snap(a.clone()), &a, 2000, 2000, 1.0);
        assert_eq!(areas, Some(vec![]));
    }

    #[test]
    fn recolored_glyph_marks_only_its_rectangle() {
        let old = scene(vec![
            quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE),
            quad_mesh(100.0, 200.0, 8.0, 12.0, Color32::WHITE),
        ]);
        let new = scene(vec![
            quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE),
            quad_mesh(100.0, 200.0, 8.0, 12.0, Color32::from_gray(128)),
        ]);
        let areas = changed_areas(&snap(old), &new, 2000, 2000, 1.0).expect("delta");
        assert_eq!(areas.len(), 1);
        let [l, t, r, b] = areas[0];
        assert!(l <= 99 && t <= 199 && r >= 109 && b >= 213, "{areas:?}");
        // Не задевает соседний символ.
        assert!(l > 20, "{areas:?}");
    }

    #[test]
    fn structural_changes_fall_back_to_full_frame() {
        let base = scene(vec![quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE)]);
        let s = snap(base.clone());
        // вершина добавилась
        let mut more = quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE);
        more.vertices.push(Vertex::default());
        assert_eq!(changed_areas(&s, &scene(vec![more]), 2000, 2000, 1.0), None);
        // другой индексный буфер
        let mut mixed = quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE);
        mixed.indices.swap(1, 2);
        assert_eq!(
            changed_areas(&s, &scene(vec![mixed]), 2000, 2000, 1.0),
            None
        );
        // другой масштаб или размер окна
        assert_eq!(changed_areas(&s, &base, 2001, 2000, 1.0), None);
        assert_eq!(changed_areas(&s, &base, 2000, 2000, 1.5), None);
        // примитивов стало больше
        let two = scene(vec![
            quad_mesh(10.0, 10.0, 5.0, 8.0, Color32::WHITE),
            quad_mesh(20.0, 10.0, 5.0, 8.0, Color32::WHITE),
        ]);
        assert_eq!(changed_areas(&s, &two, 2000, 2000, 1.0), None);
    }

    #[test]
    fn many_spread_changes_collapse_to_six_areas_or_full_frame() {
        // восемь далёких точек → не больше шести прямоугольников
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..8u16 {
            let x = 100.0 + f32::from(i % 4) * 450.0;
            let y = 100.0 + f32::from(i / 4) * 900.0;
            old.push(quad_mesh(x, y, 6.0, 8.0, Color32::WHITE));
            new.push(quad_mesh(x, y, 6.0, 8.0, Color32::from_gray(90)));
        }
        let areas = changed_areas(&snap(scene(old)), &scene(new), 2000, 2000, 1.0).expect("delta");
        assert!(!areas.is_empty() && areas.len() <= 6, "{areas:?}");
        // а вот полотно, где поменялось почти всё, дельтой не рисуем
        let all_old: Vec<_> = (0..40u16)
            .map(|i| {
                quad_mesh(
                    f32::from(i % 8) * 240.0,
                    f32::from(i / 8) * 380.0,
                    200.0,
                    300.0,
                    Color32::WHITE,
                )
            })
            .collect();
        let all_new: Vec<_> = (0..40u16)
            .map(|i| {
                quad_mesh(
                    f32::from(i % 8) * 240.0,
                    f32::from(i / 8) * 380.0,
                    200.0,
                    300.0,
                    Color32::from_gray(90),
                )
            })
            .collect();
        assert_eq!(
            changed_areas(&snap(scene(all_old)), &scene(all_new), 2000, 2000, 1.0),
            None
        );
    }

    #[test]
    fn delta_frame_matches_full_render_pixel_for_pixel() {
        let ctx = egui::Context::default();
        let (w, h) = (160u32, 80u32);
        let ppp = 1.0f32;
        let frame = |t: f64, color: Color32| -> (Vec<ClippedPrimitive>, egui::TexturesDelta) {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(160.0, 80.0))),
                time: Some(t),
                ..Default::default()
            };
            let out = ctx.run_ui(raw, |ui| {
                egui::Area::new(egui::Id::unique("t"))
                    .fixed_pos(Pos2::new(8.0, 8.0))
                    .show(ui.ctx(), |ui| {
                        ui.label(
                            egui::RichText::new("clover ⚙ delta 12")
                                .color(color)
                                .monospace(),
                        );
                    });
            });
            let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
            (prims, out.textures_delta)
        };
        // Первый проход egui рисует пусто (Area ещё измеряется), но именно в нём
        // рождается шрифтовой атлас — его текстуры должны дойти до растра.
        let (warm, mut d0) = frame(0.0, Color32::WHITE);
        let seed0 = d0.clone();
        let (prims1, mut d1) = frame(0.1, Color32::WHITE);
        let seed1 = d1.clone();
        // Второй кадр: изменился только цвет надписи.
        let (prims2, d2) = frame(1.0, Color32::from_rgb(255, 140, 70));
        let seed2 = d2.clone();

        let mut live = Raster::default();
        live.render(w, h, ppp, &warm, &mut d0).expect("warm-up");
        live.render(w, h, ppp, &prims1, &mut d1)
            .expect("first frame");
        let snap = Snapshot {
            width: w,
            height: h,
            ppp,
            prims: prims1,
        };
        let areas = changed_areas(&snap, &prims2, w as usize, h as usize, ppp).expect("areas");
        assert!(
            !areas.is_empty(),
            "цвет надписи изменился — прямоугольники обязаны быть"
        );
        let mut da = seed2.clone();
        live.render_rects(w, h, ppp, &prims2, &mut da, &areas)
            .expect("partial frame");
        let partial = live.frame().to_vec();

        // Эталон: те же три кадра, но целиком и с чистой поверхности.
        let mut fresh = Raster::default();
        let (mut e0, mut e1, mut e2) = (seed0, seed1, seed2);
        fresh
            .render(w, h, ppp, &warm, &mut e0)
            .expect("ref warm-up");
        fresh
            .render(w, h, ppp, &snap.prims, &mut e1)
            .expect("ref first");
        fresh
            .render(w, h, ppp, &prims2, &mut e2)
            .expect("ref second");
        let full = fresh.frame();
        assert_eq!(partial.len(), full.len());
        let diff = partial.iter().zip(full).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 0, "дельта-кадр разошёлся с полным в {diff} пикселях");
    }
}
