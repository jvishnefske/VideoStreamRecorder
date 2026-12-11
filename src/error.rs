//! The recorder's errors.

use std::fmt;

/// Why a recorder operation failed.
#[derive(Debug)]
pub enum RecorderError {
    /// A file or process operation failed.
    Io(std::io::Error),
    /// The stream is recording already.
    AlreadyRecording,
    /// The stream is not recording.
    NotRecording,
    /// The disk is over its threshold.
    DiskFull,
    /// No stream has this id.
    UnknownStream(String),
    /// The configuration is not usable.
    Config(String),
}

impl fmt::Display for RecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecorderError::Io(e) => write!(f, "IO error: {e}"),
            RecorderError::AlreadyRecording => f.write_str("Recording already in progress"),
            RecorderError::NotRecording => f.write_str("Recording not active"),
            RecorderError::DiskFull => f.write_str("Disk full - cannot continue recording"),
            RecorderError::UnknownStream(id) => write!(f, "Stream not found: {id}"),
            RecorderError::Config(why) => write!(f, "Configuration: {why}"),
        }
    }
}

impl std::error::Error for RecorderError {}

impl From<std::io::Error> for RecorderError {
    fn from(e: std::io::Error) -> Self {
        RecorderError::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_says_what_went_wrong() {
        assert_eq!(
            RecorderError::AlreadyRecording.to_string(),
            "Recording already in progress"
        );
        assert_eq!(
            RecorderError::NotRecording.to_string(),
            "Recording not active"
        );
        assert_eq!(
            RecorderError::DiskFull.to_string(),
            "Disk full - cannot continue recording"
        );
        assert_eq!(
            RecorderError::UnknownStream("cam9".into()).to_string(),
            "Stream not found: cam9"
        );
        assert_eq!(
            RecorderError::Config("no streams".into()).to_string(),
            "Configuration: no streams"
        );
        let io: RecorderError = std::io::Error::new(std::io::ErrorKind::NotFound, "gone").into();
        assert!(matches!(io, RecorderError::Io(_)));
        assert!(io.to_string().contains("IO error: gone"));
        assert!(format!("{:?}", RecorderError::DiskFull).contains("DiskFull"));
    }
}
