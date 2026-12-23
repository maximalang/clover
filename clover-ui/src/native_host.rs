//! Single Windows message loop. egui owns the application and input semantics;
//! Windows retains the last shaped DIB. Moving/exposing a static window is not a
//! request to re-tessellate or upload its contents.
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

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
        let pixels = u.raster.render(
            size.width,
            size.height,
            out.pixels_per_point,
            &prims,
            &mut out.textures_delta,
        )?;
        #[cfg(test)]
        let stage_raster = trace.elapsed().as_secs_f64() * 1000.;
        let changed = u.surface.present(
            size.width,
            size.height,
            pixels,
            u.app.scale != u.app.scale_target,
        )?;
        #[cfg(test)]
        let stage_present = trace.elapsed().as_secs_f64() * 1000.;
        #[cfg(not(test))]
        let _ = changed;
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
