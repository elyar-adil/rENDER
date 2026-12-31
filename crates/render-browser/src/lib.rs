//! Native browser chrome and application models for the Rust renderer.

pub mod cache;
pub mod chrome;
pub mod compositor;
pub mod cors;
pub mod editor;
pub mod favicon;
pub mod font_backend;
pub mod font_faces;
pub mod font_matching;
pub mod geometry;
pub mod gpu_presenter;
pub mod headless;
pub mod home;
pub mod images;
pub mod model;
pub mod navigation;
pub mod pipeline;
pub mod resources;
pub mod scripts;
pub mod settings;
pub mod worker;

#[cfg(test)]
mod graphics;
