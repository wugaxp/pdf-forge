//! Zip writer for Office files using `craft-zip`.

use craft_zip::{Compression, Writer};

/// Zip archive writer wrapping [`Writer`].
#[derive(Default)]
pub struct Zip {
    writer: Writer,
}

impl Zip {
    /// Add a file. Already-compressed data (images) is stored; the rest is deflated. A write
    /// error (a size past the zip format's limits, a duplicate name) is returned, not dropped.
    pub fn add(&mut self, name: &str, data: &[u8], compress: bool) -> Result<(), craft_zip::Error> {
        let compression = if compress { Compression::Deflated } else { Compression::Stored };
        self.writer.add(name, data, compression)
    }

    /// Finish the archive: the bytes, or the error that ended it (never an empty archive).
    pub fn finish(self) -> Result<Vec<u8>, craft_zip::Error> {
        self.writer.finish()
    }
}
