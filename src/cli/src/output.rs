// Copyright 2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{
    io::{self, Write},
    time::Duration,
};

use serde::Serialize;

use crate::error::{Error, Result};

fn map_stdout_io_error(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::BrokenPipe { Error::BrokenPipe } else { Error::Io(err) }
}

/// Writes `line` followed by a newline and flushes `out`, mapping `EPIPE` to
/// [`Error::BrokenPipe`] so `run_cli` exits cleanly on closed pipes.
pub fn write_line(out: &mut impl Write, line: &str) -> Result<()> {
    writeln!(out, "{line}").map_err(map_stdout_io_error)?;
    out.flush().map_err(map_stdout_io_error)
}

pub fn write_json_line<T: Serialize>(out: &mut impl Write, value: &T) -> Result<()> {
    let json = serde_json::to_string(value)?;
    write_line(out, &json)
}

/// Runs `f` once, or repeatedly with `interval` between polls when `continuous`
/// is set, propagating the first error returned by `f` (such as
/// [`Error::BrokenPipe`], handled by `run_cli`).
pub fn repeat_with_interval(
    continuous: bool,
    interval: Duration,
    mut f: impl FnMut() -> Result<()>,
) -> Result<()> {
    loop {
        f()?;
        if !continuous {
            return Ok(());
        }
        std::thread::sleep(interval);
    }
}
