//! The ROS build backend's building blocks, also usable as a library (e.g. by
//! RoboStack's recipe generator): package.xml parsing with REP 149 condition
//! evaluation, package.xml licenses as SPDX, rosdep -> conda package mapping,
//! RoboStack's requirement rules and build script templates, and workspace
//! discovery.

// This crate is an edge of the error handling, where errors become `miette::Report`s.
#![allow(clippy::disallowed_types, clippy::disallowed_macros)]

pub mod build_script;
pub mod config;
pub mod distro;
pub mod license;
pub mod metadata;
pub mod package_map;
pub mod package_xml;
pub mod requirements;
pub mod workspace_discovery;
