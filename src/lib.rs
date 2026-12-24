pub mod app;
#[cfg(test)]
mod app_tests;
pub mod auth;
pub mod aws;
pub mod connections;
pub mod format;
pub mod gcs;
mod icon;
pub mod s3;
pub mod storage;
pub mod task;
pub mod transfer;
mod ui;
mod view;

pub use ui::run;
