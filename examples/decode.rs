//! Writes the decoded samples of a file as raw 32 bit, to compare decoders.
use std::io::Write;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::path::PathBuf::from(std::env::args().nth(1).ok_or("usage: decode FILE")?);
    let ext = path.extension().and_then(|e| e.to_str());
    let mut decoder = ampd::decode::Decoder::open(Box::new(std::fs::File::open(&path)?), ext)?;
    eprintln!("{:?} {:?} ms", decoder.format(), decoder.duration_ms());
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    while let Some(block) = decoder.next()? {
        for s in block.samples {
            out.write_all(&s.to_le_bytes())?;
        }
    }
    Ok(())
}
