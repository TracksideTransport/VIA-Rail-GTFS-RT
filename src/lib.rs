//! VIA Rail GTFS-Realtime service: converts VIA Rail's tracker JSON and static GTFS into
//! GTFS-Realtime feeds.

#![forbid(unsafe_code)]

pub mod build;
pub mod config;
pub mod gtfs_rt;
pub mod http;
pub mod matcher;
pub mod orchestrator;
pub mod static_feed;
pub mod store;
pub mod timeutil;
pub mod tracker;
