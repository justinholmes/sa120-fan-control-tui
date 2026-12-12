use std::fmt;
use std::io::{self, Write};

pub(crate) fn log(args: fmt::Arguments<'_>) {
    log_to(&mut io::stderr().lock(), args);
}

pub(crate) fn log_to(out: &mut impl Write, args: fmt::Arguments<'_>) {
    let _ = writeln!(out, "{args}");
}
