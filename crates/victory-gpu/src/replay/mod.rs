//! One frame's D3D12 work recorded and run again, to find out what it costs
//! the card and to try changes on it in seconds (docs/replay.md).
//!
//! [`record`] hooks the host's D3D12 objects (`hook`) and keeps what a frame
//! needs; `snap` writes one frame down; [`play`] runs it. `wire` is what a
//! capture holds, `pso` pipeline descriptions, `states` the states textures
//! are in, `edit` the experiments, `tweak` state experiments (`--pso`,
//! `--root`, `--sampler`), `gpu` helpers.

// A tool's tables of what it found: named types would not say more.
#![allow(clippy::type_complexity)]

pub mod edit;
mod gpu;
mod hook;
pub mod play;
mod pso;
pub mod record;
mod snap;
mod states;
pub mod tweak;
mod wire;
pub mod when;
