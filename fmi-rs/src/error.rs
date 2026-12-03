use std::{ffi::NulError, path::PathBuf};

use thiserror::Error;

use crate::dae::DaeManifestError;
#[cfg(feature = "zip")]
use crate::{model_description::ModelDescriptionError, zip::ZipError};

#[derive(Debug, Error)]
pub enum Error {
    #[cfg(feature = "wasm")]
    #[error("Wasm error: {0}")]
    Wasm(#[from] wasmtime::Error),

    #[error("Failed to load model description: {0}")]
    ModelDescription(#[from] ModelDescriptionError),

    #[error("Failed to load FMI-LS-DAE manifest: {0}")]
    DaeManifest(#[from] DaeManifestError),

    #[error("Failed to load platform binary '{path}': {source}")]
    Library {
        path: PathBuf,
        source: libloading::Error,
    },

    #[error("Failed to load symbol '{name}' from platform binary: {source}")]
    Symbol {
        name: String,
        source: libloading::Error,
    },

    #[error("Failed to open '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("Failed to instantiate FMU")]
    Instantiation,

    #[error("FMI call failed with status {status}")]
    FMICall { status: String },

    #[error("Interface type not supported")]
    InterfaceType,

    #[error("Illegal simulation parameter: {0}")]
    Parameter(String),

    #[error("String contains a NUL byte: {0}")]
    Nul(#[from] NulError),

    #[error(
        "The next event time ({next_event_time}) must be greater than the current time ({time}) at relative tolerance {relative_tolerance}"
    )]
    NextEventTime {
        time: f64,
        next_event_time: f64,
        relative_tolerance: f64,
    },

    #[error("Failed to parse value: {0}")]
    Parse(String),

    #[error("Solver error: {0}")]
    Solver(String),

    #[cfg(feature = "zip")]
    #[error("Failed to extract Zip archive: {0}")]
    Zip(#[from] ZipError),

    #[error("Index out of bounds")]
    IndexOutOfBounds,
}

impl Error {
    /// Helper to easily wrap an IO error with its path
    pub fn io(path: impl Into<std::path::PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Error::Io { source, path }
    }

    pub fn fmi_call_failed(status: impl std::fmt::Debug) -> Self {
        Self::FMICall {
            status: format!("{status:?}"),
        }
    }
}
