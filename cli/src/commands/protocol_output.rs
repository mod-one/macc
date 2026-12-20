//! Fallible transport for the CLI commands called by performer subprocesses.
//! Losing the reader cannot certify delivery of a checkpoint or a task result.
use macc_core::{MaccError, Result};
use std::{fmt::Arguments, io::Write};

pub(super) fn emit(message: Arguments<'_>) -> Result<()> {
    write_to(&mut std::io::stdout().lock(), message)
}

fn write_to(writer: &mut impl Write, message: Arguments<'_>) -> Result<()> {
    writer
        .write_fmt(message)
        .and_then(|_| writer.flush())
        .map_err(|source| MaccError::Io {
            path: "stdout".into(),
            action: "write protocol output".into(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_exact_protocol_bytes() {
        let mut bytes = Vec::new();
        write_to(&mut bytes, format_args!("result\n")).unwrap();
        assert_eq!(bytes, b"result\n");
    }

    #[cfg(unix)]
    #[test]
    fn disconnected_reader_returns_an_io_error_without_panicking() {
        use std::os::unix::net::UnixStream;
        let (mut writer, reader) = UnixStream::pair().unwrap();
        drop(reader);
        assert!(matches!(write_to(&mut writer,format_args!("result\n")),
            Err(MaccError::Io{source,..}) if source.kind()==std::io::ErrorKind::BrokenPipe));
    }
}
