#![allow(
    clippy::arc_with_non_send_sync,
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::redundant_field_names,
    clippy::unwrap_used
)]

use std::fs;

use fmi_rs::fmu::list_supported_platforms;
use tempfile::TempDir;

#[test]
fn lists_binary_platforms_sorted() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::create_dir_all(root.join("binaries/x86_64-linux")).expect("mkdir");
    fs::create_dir_all(root.join("binaries/win64")).expect("mkdir");
    fs::write(root.join("modelDescription.xml"), b"<fmiModelDescription/>").expect("write");

    let platforms = list_supported_platforms(root).expect("list");
    assert_eq!(platforms, ["win64", "x86_64-linux"]);
}

#[test]
fn empty_when_no_platform_layout() {
    let tmp = TempDir::new().expect("tempdir");
    let platforms = list_supported_platforms(tmp.path()).expect("list");
    assert!(platforms.is_empty());
}
