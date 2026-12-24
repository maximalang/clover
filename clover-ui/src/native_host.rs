//! Single Windows message loop. egui owns the application and input semantics;
//! Windows retains the last shaped DIB. Moving/exposing a static window is not a
//! request to re-tessellate or upload its contents.
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use egui::epaint::{ClippedPrimitive, Primitive};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use winit::{
    application::ApplicationHandler,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::windows::{EventLoopBuilderExtWindows, WindowExtWindows},
    window::{Window, WindowId},
};

use super::{Clover, egui, native_raster::Raster, native_surface::Surface};

#[derive(Clone, Copy)]
struct Wake(Instant);
thread_local! {static DRAWING:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
struct UiWindow {
    input: egui_winit::State,
    ctx: egui::Context,
    app: Clover,
    raster: Raster,
    surface: Surface,
    hover: Option<(usize, super::Act)>,
    buttons: u8,
    first: bool,
    // Last tessellated scene, the reference a delta frame is compared against.
    snap: Option<Snapshot>,
    // Drop the input bridge, tray and retained DIB while their HWND is valid.
    win: Window,
}
struct Host {
    builder: egui::ViewportBuilder,
    proxy: winit::event_loop::EventLoopProxy<Wake>,
    ui: Option<UiWindow>,
    due: Option<Instant>,
    dirty: bool,
    error: Option<String>,
    #[cfg(test)]
    trial: Option<trial::Trial>,
}
impl Host {
    fn start(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let ctx = egui::Context::default();
        let builder = self
            .builder
            .clone()
            .with_transparent(false)
            .with_visible(false);
        let win = egui_winit::create_window(&ctx, el, &builder).map_err(|e| e.to_string())?;
        win.set_undecorated_shadow(false);
        let hwnd = match win.window_handle().map_err(|e| e.to_string())?.as_raw() {
            RawWindowHandle::Win32(w) => HWND(w.hwnd.get() as *mut _),
            _ => return Err("Expected Windows HWND".into()),
        };
        let input = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            &win,
            Some(win.scale_factor() as f32),
            win.theme(),
            Some(8192),
        );
        let proxy = self.proxy.clone();
        ctx.set_request_repaint_callback(move |info| {
            if !DRAWING.with(|v| v.get())
                && let Some(due) = Instant::now().checked_add(info.delay)
            {
                let _ = proxy.send_event(Wake(due));
            }
        });
        let surface = Surface::new(hwnd)?;
        let app = Clover::for_window(&ctx, Some(hwnd));
        self.ui = Some(UiWindow {
            win,
            input,
            ctx,
            app,
            raster: Raster::default(),
            surface,
            hover: None,
            buttons: 0,
            first: true,
            snap: None,
        });
        #[cfg(test)]
        if let Some(q) = &mut self.trial {
            q.seed(&mut self.ui.as_mut().unwrap().app);
        }
        self.paint(el)
    }
    fn request(&mut self) {
        self.dirty = true;
        if let Some(u) = &self.ui {
            u.win.request_redraw();
        }
    }
    fn paint(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        self.dirty = false;
        self.due = None;
        let Some(u) = self.ui.as_mut() else {
            return Ok(());
        };
        if !u.first && u.win.is_visible() == Some(false) {
            u.app.was_visible = false;
            // A hidden window may come back with a recreated layered surface.
            u.snap = None;
            return Ok(());
        }
        let size = u.win.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let mut raw = u.input.take_egui_input(&u.win);
        egui_winit::update_viewport_info(
            raw.viewports.entry(egui::ViewportId::ROOT).or_default(),
            &u.ctx,
            &u.win,
            u.first,
        );
        #[cfg(test)]
        let trace = Instant::now();
        #[cfg(test)]
        if let Some(q) = &mut self.trial {
            q.before(&mut u.app, raw.time.unwrap_or(0.), &mut raw.events);
        }
        DRAWING.with(|x| x.set(true));
        let mut out = u.ctx.run_ui(raw, |ui| u.app.draw_ui(ui));
        DRAWING.with(|x| x.set(false));
        #[cfg(test)]
        let stage_ui = trace.elapsed().as_secs_f64() * 1000.;
        let prims = u.ctx.tessellate(out.shapes, out.pixels_per_point);
        #[cfg(test)]
        let stage_tess = trace.elapsed().as_secs_f64() * 1000.;
        // When the frame is structurally the same as the published one (same
        // shapes, same textures), only the rectangles of vertices that really
        // changed are repainted and uploaded. Any doubt means a full frame.
        let fresh = out.textures_delta.set.is_empty() && out.textures_delta.free.is_empty();
        let areas = if fresh {
            u.snap.as_ref().and_then(|s| {
                changed_areas(
                    s,
                    &prims,
                    size.width as usize,
                    size.height as usize,
                    out.pixels_per_point,
                )
            })
        } else {
            None
        };
        #[cfg(test)]
        let t_render = trace.elapsed();
        #[cfg(test)]
        if std::env::var_os("CLOVER_QA_PROFILE").is_some() {
            match &areas {
                None => eprintln!("delta full"),
                Some(a) => eprintln!(
                    "delta rects={} px={} of {}",
                    a.len(),
                    a.iter()
                        .map(|r| (r[2] - r[0]) * (r[3] - r[1]))
                        .sum::<usize>(),
                    size.width as usize * size.height as usize
                ),
            }
        }
        let frame = Frame {
            width: size.width,
            height: size.height,
            ppp: out.pixels_per_point,
            prims: &prims,
        };
        let (pixels, changed) = paint_native(
            &mut u.raster,
            &mut u.surface,
            u.app.scale != u.app.scale_target,
            &frame,
            &mut out.textures_delta,
            areas.as_deref(),
        )?;
        #[cfg(test)]
        let (stage_raster, stage_present) = (
            t_render.as_secs_f64() * 1000.,
            trace.elapsed().as_secs_f64() * 1000.,
        );
        u.snap = Some(Snapshot {
            width: size.width,
            height: size.height,
            ppp: out.pixels_per_point,
            prims,
        });
        #[cfg(not(test))]
        let _ = (changed, pixels);
        u.input
            .handle_platform_output_with_event_loop(&u.win, el, out.platform_output);
        // Only the root viewport is used by Clover. Its own controls already perform
        // editing/copy; keep winit-native window movement and visibility commands.
        if let Some(v) = out.viewport_output.get(&egui::ViewportId::ROOT) {
            let mut info = egui::ViewportInfo::default();
            let mut actions = vec![];
            egui_winit::process_viewport_commands(
                &u.ctx,
                &mut info,
                v.commands.clone(),
                &u.win,
                &mut actions,
            );
            self.due = Instant::now().checked_add(v.repaint_delay);
        }
        u.first = false;
        #[cfg(test)]
        if let Some(q) = &mut self.trial
            && q.after(
                trace,
                changed,
                pixels,
                (size.width, size.height),
                &mut self.due,
                [stage_ui, stage_tess, stage_raster, stage_present],
            )
        {
            el.exit();
        }
        Ok(())
    }
}
impl ApplicationHandler<Wake> for Host {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.ui.is_none()
            && let Err(e) = self.start(el)
        {
            self.error = Some(e);
            el.exit();
        }
    }
    fn user_event(&mut self, _: &ActiveEventLoop, Wake(due): Wake) {
        self.due = Some(self.due.map_or(due, |old| old.min(due)));
    }
    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, ev: WindowEvent) {
        let Some(u) = self.ui.as_mut() else { return };
        if id != u.win.id() {
            return;
        }
        match ev {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                el.exit();
                return;
            }
            WindowEvent::RedrawRequested => {
                if self.dirty
                    && let Err(e) = self.paint(el)
                {
                    self.error = Some(e);
                    el.exit();
                }
                return;
            }
            WindowEvent::Moved(_) => return, // OS moves the already-retained pixels
            _ => {}
        }
        let mut need = true;
        match &ev {
            WindowEvent::CursorMoved { position, .. } if u.buttons == 0 => {
                let ppp = egui_winit::pixels_per_point(&u.ctx, &u.win);
                let at = egui::pos2(position.x as f32 / ppp, position.y as f32 / ppp);
                let hit = u
                    .app
                    .hits
                    .iter()
                    .enumerate()
                    .find(|(_, (r, _))| r.contains(at))
                    .map(|(i, (_, a))| (i, *a));
                need = hit != u.hover;
                u.hover = hit;
                let e = &mut u.input.egui_input_mut().events;
                if matches!(e.last(), Some(egui::Event::PointerMoved(_))) {
                    e.pop();
                }
            }
            WindowEvent::MouseInput { state, .. } => {
                if *state == ElementState::Pressed {
                    u.buttons = u.buttons.saturating_add(1)
                } else {
                    u.buttons = u.buttons.saturating_sub(1)
                }
            }
            WindowEvent::Focused(false) => {
                u.buttons = 0;
                u.hover = None;
            }
            WindowEvent::CursorLeft { .. } => {
                u.hover = None;
            }
            _ => {}
        }
        let rr = u.input.on_window_event(&u.win, &ev);
        if need
            && (rr.repaint
                || matches!(
                    ev,
                    WindowEvent::Resized(_)
                        | WindowEvent::ScaleFactorChanged { .. }
                        | WindowEvent::Focused(_)
                        | WindowEvent::Occluded(false)
                ))
        {
            self.request();
        }
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.due.is_some_and(|t| t <= Instant::now()) {
            self.due = None;
            self.request();
        }
        el.set_control_flow(self.due.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
/// Last tessellated scene: the reference a delta frame is compared against.
struct Snapshot {
    width: u32,
    height: u32,
    ppp: f32,
    prims: Vec<ClippedPrimitive>,
}

/// Half-open pixel rectangle `[left, top, right, bottom)` of the frame.
type Area = [usize; 4];

/// Размер кадра, масштаб и его тесселированные примитивы.
#[derive(Clone, Copy)]
struct Frame<'a> {
    width: u32,
    height: u32,
    ppp: f32,
    prims: &'a [ClippedPrimitive],
}

fn paint_native<'a>(
    raster: &'a mut Raster,
    surface: &mut Surface,
    whole: bool,
    frame: &Frame<'_>,
    textures: &mut egui::TexturesDelta,
    areas: Option<&[Area]>,
) -> Result<(&'a [u32], bool), String> {
    let Frame {
        width,
        height,
        ppp,
        prims,
    } = *frame;
    if let Some(areas) = areas {
        if areas.is_empty() {
            // Pixel-identical to the published frame: nothing to do.
            return Ok((raster.frame(), false));
        }
        #[cfg(test)]
        let t0 = Instant::now();
        let pixels = raster.render_rects(width, height, ppp, prims, textures, areas)?;
        #[cfg(test)]
        let t_draw = t0.elapsed();
        let ok = surface.present_rects(width, height, pixels, areas)?;
        #[cfg(test)]
        if std::env::var_os("CLOVER_QA_PROFILE").is_some() {
            eprintln!(
                "partial draw={:.2}ms uplw={:.2}ms rects={}",
                t_draw.as_secs_f64() * 1000.,
                t0.elapsed().as_secs_f64() * 1000. - t_draw.as_secs_f64() * 1000.,
                areas.len()
            );
        }
        if ok {
            return Ok((pixels, true));
        }
        // Layer was recreated or a partial upload failed: publish the whole
        // retained frame (it already equals a full render pixel for pixel).
        let changed = surface.present(width, height, pixels, false)?;
        return Ok((pixels, changed));
    }
    let pixels = raster.render(width, height, ppp, prims, textures)?;
    let changed = surface.present(width, height, pixels, whole)?;
    Ok((pixels, changed))
}

/// Pixel area of a primitive, padded generously so the raster's rounding and
/// anti-aliasing never clip a changed pixel.
fn px_area(
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    ppp: f32,
    w: usize,
    h: usize,
) -> Option<Area> {
    let l = (min_x * ppp).floor() - 1.0;
    let t = (min_y * ppp).floor() - 1.0;
    let r = (max_x * ppp).ceil() + 1.0;
    let b = (max_y * ppp).ceil() + 1.0;
    if !(l.is_finite() && t.is_finite() && r.is_finite() && b.is_finite()) {
        return None;
    }
    let l = l.max(0.0) as usize;
    let t = t.max(0.0) as usize;
    let r = (r.max(0.0) as usize).min(w);
    let b = (b.max(0.0) as usize).min(h);
    (l < r && t < b).then_some([l, t, r, b])
}

/// Rectangles of the retained frame that must be repainted so that it matches
/// the new scene. `None` means the scene changed structurally and the frame
/// must be rendered whole. `Some(vec![])` means nothing visible changed.
fn changed_areas(
    prev: &Snapshot,
    prims: &[ClippedPrimitive],
    width: usize,
    height: usize,
    ppp: f32,
) -> Option<Vec<Area>> {
    if prev.width as usize != width || prev.height as usize != height || prev.ppp != ppp {
        return None;
    }
    if prev.prims.len() != prims.len() {
        return None;
    }
    let mut raw: Vec<Area> = Vec::new();
    for (old, new) in prev.prims.iter().zip(prims) {
        if old.clip_rect != new.clip_rect {
            return None;
        }
        let (Primitive::Mesh(a), Primitive::Mesh(b)) = (&old.primitive, &new.primitive) else {
            return None;
        };
        if a.texture_id != b.texture_id
            || a.indices != b.indices
            || a.vertices.len() != b.vertices.len()
        {
            return None;
        }
        let cl = (old.clip_rect.left() * ppp).round().max(0.0) as usize;
        let ct = (old.clip_rect.top() * ppp).round().max(0.0) as usize;
        let cr = ((old.clip_rect.right() * ppp).round().max(0.0) as usize).min(width);
        let cb = ((old.clip_rect.bottom() * ppp).round().max(0.0) as usize).min(height);
        if cl >= cr || ct >= cb {
            continue;
        }
        let (va, vb) = (&a.vertices, &b.vertices);
        let mut ix = a.indices.as_slice();
        // Walk the index buffer exactly like the rasterizer does: a rectangle
        // quad is four vertices, anything else is a triangle.
        while ix.len() >= 3 {
            let quad = if ix.len() >= 6 && ix[3] == ix[2] && ix[4] == ix[1] {
                let (p, q, r, s) = (
                    &vb[ix[0] as usize],
                    &vb[ix[1] as usize],
                    &vb[ix[2] as usize],
                    &vb[ix[5] as usize],
                );
                p.pos.y == q.pos.y
                    && r.pos.y == s.pos.y
                    && p.pos.x == r.pos.x
                    && q.pos.x == s.pos.x
                    && p.pos.x < q.pos.x
                    && p.pos.y < r.pos.y
                    && p.uv.y == q.uv.y
                    && r.uv.y == s.uv.y
                    && p.uv.x == r.uv.x
                    && q.uv.x == s.uv.x
                    && p.color == q.color
                    && p.color == r.color
                    && p.color == s.color
            } else {
                false
            };
            let (step, n) = if quad { (6, 4usize) } else { (3, 3usize) };
            let mut corners = [ix[0], ix[1], ix[2], ix[5.min(ix.len() - 1)]];
            if !quad {
                corners[3] = corners[2];
            }
            let mut moved = false;
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for &vi in &corners[..n] {
                let i = vi as usize;
                let (o, c) = (&va[i], &vb[i]);
                if o != c {
                    moved = true;
                }
                for p in [o.pos, c.pos] {
                    min_x = min_x.min(p.x);
                    min_y = min_y.min(p.y);
                    max_x = max_x.max(p.x);
                    max_y = max_y.max(p.y);
                }
            }
            if moved && let Some(area) = px_area(min_x, min_y, max_x, max_y, ppp, width, height) {
                let l = area[0].max(cl);
                let t = area[1].max(ct);
                let r = area[2].min(cr);
                let b = area[3].min(cb);
                if l < r && t < b {
                    raw.push([l, t, r, b]);
                }
            }
            ix = &ix[step..];
        }
    }
    merge_areas(raw, width, height)
}

/// Join changed rectangles into a few padded islands. `None` when so much of
/// the frame changed that rendering it whole is cheaper than many patches.
fn merge_areas(mut rects: Vec<Area>, width: usize, height: usize) -> Option<Vec<Area>> {
    const PAD: usize = 4;
    const MAX_AREAS: usize = 6;
    rects.sort_unstable();
    let mut islands: Vec<Area> = Vec::new();
    for mut rect in rects {
        let mut i = 0;
        while i < islands.len() {
            let o = islands[i];
            if o[0] <= rect[2] + PAD
                && rect[0] <= o[2] + PAD
                && o[1] <= rect[3] + PAD
                && rect[1] <= o[3] + PAD
            {
                islands.swap_remove(i);
                rect = [
                    o[0].min(rect[0]),
                    o[1].min(rect[1]),
                    o[2].max(rect[2]),
                    o[3].max(rect[3]),
                ];
                i = 0;
            } else {
                i += 1;
            }
        }
        islands.push(rect);
    }
    let area = |r: &Area| (r[2] - r[0]) * (r[3] - r[1]);
    let limit = width * height * 9 / 20;
    if islands.iter().map(area).sum::<usize>() > limit {
        return None;
    }
    while islands.len() > MAX_AREAS {
        let mut best = (usize::MAX, 0usize, 1usize);
        for i in 0..islands.len() {
            for j in i + 1..islands.len() {
                let u = [
                    islands[i][0].min(islands[j][0]),
                    islands[i][1].min(islands[j][1]),
                    islands[i][2].max(islands[j][2]),
                    islands[i][3].max(islands[j][3]),
                ];
                let cost = area(&u);
                if cost < best.0 {
                    best = (cost, i, j);
                }
            }
        }
        let (_, i, j) = best;
        let u = [
            islands[i][0].min(islands[j][0]),
            islands[i][1].min(islands[j][1]),
            islands[i][2].max(islands[j][2]),
            islands[i][3].max(islands[j][3]),
        ];
        islands.swap_remove(j);
        islands[i] = u;
        if islands.iter().map(area).sum::<usize>() > limit {
            return None;
        }
    }
    Some(islands)
}

pub(super) fn run(builder: egui::ViewportBuilder) -> Result<(), super::renderer::NativeError> {
    use super::renderer::NativeError;
    let mut eb = EventLoop::<Wake>::with_user_event();
    eb.with_any_thread(true);
    let e = eb
        .build()
        .map_err(|e| NativeError::Startup(e.to_string()))?;
    let mut h = Host {
        builder,
        proxy: e.create_proxy(),
        ui: None,
        due: None,
        dirty: true,
        error: None,
        #[cfg(test)]
        trial: trial::Trial::from_env(),
    };
    let run_error = e.run_app(&mut h).err().map(|e| e.to_string());
    if let Some(error) = h.error.take().or(run_error) {
        // first changes only after Surface::present succeeded. Never silently
        // replace a user's already-running session with a fresh process.
        if h.ui.as_ref().is_some_and(|u| !u.first) {
            Err(NativeError::Running(error))
        } else {
            Err(NativeError::Startup(error))
        }
    } else {
        Ok(())
    }
}
#[cfg(test)]
mod delta_tests;
#[cfg(test)]
mod trial {
    use super::*;
    #[derive(Clone, Copy)]
    struct Row {
        t: f64,
        call_ms: f64,
        changed: bool,
        ui_ms: f64,
        tess_ms: f64,
        raster_ms: f64,
        present_ms: f64,
        w: u32,
        h: u32,
    }
    pub struct Trial {
        start: Instant,
        len: f64,
        at: Option<f64>,
        file: std::path::PathBuf,
        marker: Option<std::path::PathBuf>,
        wrote: bool,
        rows: Vec<Row>,
        wheel: Option<(f64, f64, usize)>,
        wheel_sent: usize,
    }
    impl Trial {
        pub fn from_env() -> Option<Self> {
            Some(Self {
                start: Instant::now(),
                len: std::env::var("CLOVER_QA_SECONDS").ok()?.parse().ok()?,
                at: std::env::var("CLOVER_QA_INJECT_AT")
                    .ok()
                    .and_then(|v| v.parse().ok()),
                file: std::env::var("CLOVER_QA_FRAME_LOG").ok()?.into(),
                marker: std::env::var_os("CLOVER_QA_EVENTS_RESULT").map(Into::into),
                wrote: false,
                rows: vec![],
                wheel: std::env::var("CLOVER_QA_WHEEL_AT").ok().and_then(|v| {
                    let start = v.parse::<f64>().ok()?;
                    let every = std::env::var("CLOVER_QA_WHEEL_EVERY")
                        .ok()
                        .and_then(|e| e.parse().ok())
                        .unwrap_or(0.08);
                    let n = std::env::var("CLOVER_QA_WHEEL_N")
                        .ok()
                        .and_then(|e| e.parse().ok())
                        .unwrap_or(5);
                    Some((start, every, n))
                }),
                wheel_sent: 0,
            })
        }
        pub fn seed(&mut self, app: &mut Clover) {
            self.start = Instant::now();
            let mut s = serde_json::json!({"action_ok":true,"leaves":{},"stats":{},"routes":{},"accounts":{}});
            for i in 0..4 {
                let k = crate::provider_name(i);
                s["leaves"][k] = serde_json::json!({"enabled":true,"ready":true});
                s["stats"][k] = serde_json::json!({"requests":24,"latency_ms":390+271*i,"rps":0.25,"share":25,"tok_s":31+i*4,"hist":[2,4,5,4,8,7,5,4,3]});
                s["accounts"][k] = serde_json::json!([]);
            }
            app.refresh(&s, 0.);
            for site in &mut app.sites {
                site.net_sys = false;
                site.vpn_on = false;
            }
        }
        pub fn before(&mut self, app: &mut Clover, egui_time: f64, events: &mut Vec<egui::Event>) {
            if let Some((start, every, n)) = self.wheel {
                while self.wheel_sent < n
                    && self.start.elapsed().as_secs_f64() >= start + every * self.wheel_sent as f64
                {
                    events.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::Vec2::new(0., 40.),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: egui::Modifiers::default(),
                    });
                    self.wheel_sent += 1;
                }
            }
            if self
                .at
                .is_some_and(|at| self.start.elapsed().as_secs_f64() >= at)
            {
                self.at = None;
                let mut s = serde_json::json!({"action_ok":true,"leaves":{},"stats":{},"routes":{},"accounts":{}});
                for i in 0..4 {
                    let k = crate::provider_name(i);
                    s["leaves"][k] = serde_json::json!({"enabled":true,"ready":true});
                    s["stats"][k] = serde_json::json!({"requests":24+usize::from(i==0),"latency_ms":390+271*i,"rps":0.25,"share":25,"tok_s":31+i*4,"hist":[2,4,5,4,8,7,5,4,3]});
                    s["accounts"][k] = serde_json::json!([]);
                }
                app.refresh(&s, egui_time);
            }
        }
        pub fn after(
            &mut self,
            trace: Instant,
            changed: bool,
            pixels: &[u32],
            size: (u32, u32),
            due: &mut Option<Instant>,
            stages: [f64; 4],
        ) -> bool {
            let (w, h) = size;
            let t = self.start.elapsed().as_secs_f64();
            self.rows.push(Row {
                t,
                call_ms: trace.elapsed().as_secs_f64() * 1000.,
                changed,
                ui_ms: stages[0],
                tess_ms: stages[1],
                raster_ms: stages[2],
                present_ms: stages[3],
                w,
                h,
            });
            if !self.wrote && changed {
                self.wrote = true;
                if let Some(path) = &self.marker {
                    let _ = std::fs::write(
                        path,
                        format!(
                            "presented via native UpdateLayeredWindowIndirect at {t:.6}s {w}x{h}"
                        ),
                    );
                }
                if let Some(dest) = std::env::var_os("CLOVER_QA_RASTER_DUMP") {
                    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
                    for &px in pixels {
                        let [b, g, r, a] = px.to_le_bytes();
                        for (v, bg) in [(r, 20u32), (g, 23), (b, 27)] {
                            out.push((v as u32 + (255 - u32::from(a)) * bg / 255).min(255) as u8);
                        }
                    }
                    let _ = std::fs::write(dest, out);
                }
            }
            if t >= self.len {
                let mut rows = String::from(
                    "elapsed_s,ui_call_ms,presented,ui_ms,tess_ms,raster_ms,present_ms,w,h\n",
                );
                for r in &self.rows {
                    rows += &format!(
                        "{:.6},{:.6},{},{:.3},{:.3},{:.3},{:.3},{},{}\n",
                        r.t,
                        r.call_ms,
                        r.changed,
                        r.ui_ms,
                        r.tess_ms,
                        r.raster_ms,
                        r.present_ms,
                        r.w,
                        r.h
                    );
                }
                let _ = std::fs::write(&self.file, rows);
                return true;
            }
            for s in [Some(self.len), self.at].into_iter().flatten() {
                let d = self.start + Duration::from_secs_f64(s);
                *due = Some(due.map_or(d, |x| x.min(d)));
            }
            false
        }
    }
}
#[cfg(test)]
#[test]
#[ignore = "neutral window, no accounts or provider requests"]
fn real_egui_scene() {
    assert!(std::env::var_os("CLOVER_QA_FRAME_LOG").is_some());
    let vb = crate::main_viewport().with_title("Clover isolated metrics");
    run(vb).unwrap();
}
