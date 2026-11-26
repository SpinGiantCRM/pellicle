//! Monitor names for multi-monitor tracks. The screen-cast portal gives each
//! stream a position and size but no connector name, so the compositor's
//! outputs (`wl_output` names, `xdg-output` logical geometry) are matched to
//! them. Best effort: without a match the track is "Monitor N".

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1 as mgr_v1, zxdg_output_v1 as out_v1,
};

/// One compositor output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    /// Connector name, e.g. `DP-1`.
    pub name: String,
    /// Logical position and size (compositor coordinates).
    pub pos: Option<(i32, i32)>,
    pub logical: Option<(i32, i32)>,
    /// Current mode in pixels.
    pub mode: Option<(i32, i32)>,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
}

/// The compositor's outputs, or none when that can't be read.
pub fn list() -> Vec<Output> {
    let Ok(conn) = Connection::connect_to_env() else {
        return vec![];
    };
    let Ok((globals, mut queue)) = registry_queue_init::<State>(&conn) else {
        return vec![];
    };
    let qh = queue.handle();
    let mut state = State::default();
    let outs: Vec<wl_output::WlOutput> = globals
        .contents()
        .clone_list()
        .iter()
        .filter(|g| g.interface == "wl_output")
        .enumerate()
        .map(|(i, g)| {
            state.outputs.push(Output::default());
            globals
                .registry()
                .bind::<wl_output::WlOutput, _, _>(g.name, g.version.min(4), &qh, i)
        })
        .collect();
    let mgr = globals
        .bind::<mgr_v1::ZxdgOutputManagerV1, _, _>(&qh, 2..=3, ())
        .ok();
    let _xdg: Vec<out_v1::ZxdgOutputV1> = match &mgr {
        Some(m) => outs
            .iter()
            .enumerate()
            .map(|(i, o)| m.get_xdg_output(o, &qh, i))
            .collect(),
        None => vec![],
    };
    for _ in 0..2 {
        if queue.roundtrip(&mut state).is_err() {
            return vec![];
        }
    }
    state.outputs
}

/// The title of a portal stream at `pos` with `size` (either may be
/// missing): the matching output's name and size, else "Monitor N".
pub fn title_for(
    outputs: &[Output],
    pos: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    index: usize,
) -> String {
    let by_pos = pos.and_then(|p| outputs.iter().find(|o| o.pos == Some(p)));
    let by_size = || {
        let s = size?;
        let mut m = outputs
            .iter()
            .filter(|o| o.logical == Some(s) || o.mode == Some(s));
        let first = m.next()?;
        // Only when one output has that size.
        m.next().is_none().then_some(first)
    };
    let found = by_pos.or_else(by_size).filter(|o| !o.name.is_empty());
    let px = found.and_then(|o| o.mode).or(size);
    match (found, px) {
        (Some(o), Some((w, h))) => format!("{} · {w}×{h}", o.name),
        (Some(o), None) => o.name.clone(),
        (None, Some((w, h))) => format!("Monitor {} · {w}×{h}", index + 1),
        (None, None) => format!("Monitor {}", index + 1),
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.get_mut(*i) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags
                .into_result()
                .is_ok_and(|f| f.contains(wl_output::Mode::Current)) =>
            {
                o.mode = Some((width, height))
            }
            _ => {}
        }
    }
}

impl Dispatch<mgr_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &mgr_v1::ZxdgOutputManagerV1,
        _: mgr_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<out_v1::ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &out_v1::ZxdgOutputV1,
        event: out_v1::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.get_mut(*i) else {
            return;
        };
        match event {
            out_v1::Event::LogicalPosition { x, y } => o.pos = Some((x, y)),
            out_v1::Event::LogicalSize { width, height } => o.logical = Some((width, height)),
            out_v1::Event::Name { name } if o.name.is_empty() => o.name = name,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(name: &str, pos: (i32, i32), logical: (i32, i32), mode: (i32, i32)) -> Output {
        Output {
            name: name.into(),
            pos: Some(pos),
            logical: Some(logical),
            mode: Some(mode),
        }
    }

    #[test]
    fn names_streams_by_position_then_size() {
        let outs = [
            out("DP-1", (0, 0), (2560, 1440), (2560, 1440)),
            out("HDMI-A-1", (2560, 0), (1280, 720), (1920, 1080)),
        ];
        assert_eq!(
            title_for(&outs, Some((2560, 0)), Some((1280, 720)), 1),
            "HDMI-A-1 · 1920×1080"
        );
        assert_eq!(
            title_for(&outs, None, Some((2560, 1440)), 0),
            "DP-1 · 2560×1440"
        );
        assert_eq!(
            title_for(&outs, Some((9, 9)), Some((800, 600)), 2),
            "Monitor 3 · 800×600"
        );
        assert_eq!(title_for(&[], None, None, 0), "Monitor 1");
        // Two outputs of one size and no position: no guess.
        let same = [
            out("DP-1", (0, 0), (1920, 1080), (1920, 1080)),
            out("DP-2", (1920, 0), (1920, 1080), (1920, 1080)),
        ];
        assert_eq!(
            title_for(&same, None, Some((1920, 1080)), 1),
            "Monitor 2 · 1920×1080"
        );
    }
}
