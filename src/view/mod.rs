//! `miso view`: look at PDFs, pictures, markdown, tables, source and folders without leaving the
//! terminal, and the non-interactive exports other parts of Miso use to show them inline.

mod kind;
mod pdf;

use clap::Args;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Args, Debug, Default)]
pub struct ViewArgs {
    /// Render the pages of this PDF to PNG files and print one absolute path per line
    #[arg(long, value_name = "PDF", conflicts_with = "export")]
    pub export_pages: Option<PathBuf>,
    /// Convert this picture (SVG, GIF, WebP, HEIC, JPEG...) to a PNG and print its path
    #[arg(long, value_name = "FILE")]
    pub export: Option<PathBuf>,
    /// Output folder of --export-pages / --export
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// First page to export (default 1)
    #[arg(long, requires = "export_pages")]
    pub first: Option<u32>,
    /// Last page to export (default: the last page)
    #[arg(long, requires = "export_pages")]
    pub last: Option<u32>,
    /// Width in pixels of exported pages (default: 110 dpi)
    #[arg(long, value_name = "PX", requires = "export_pages")]
    pub width: Option<u32>,
}

pub fn run(args: ViewArgs) -> Result<ExitCode, String> {
    let tools = pdf::Tools::default();
    if let Some(p) = &args.export_pages {
        let dir = args.dir.clone().ok_or("--export-pages needs --dir <dir>")?;
        for png in pdf::export_pages(&tools, p, &dir, args.first, args.last, args.width)? {
            println!("{}", png.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(f) = &args.export {
        let dir = args.dir.clone().ok_or("--export needs --dir <dir>")?;
        let png = match kind::detect(f) {
            kind::Kind::Png => std::fs::canonicalize(f).map_err(|e| format!("{}: {e}", f.display()))?,
            kind::Kind::Image => pdf::convert_image(&tools, f, &dir)?,
            _ => return Err(format!("{} is not a picture", f.display())),
        };
        println!("{}", png.display());
        return Ok(ExitCode::SUCCESS);
    }
    Err("nothing to view: give a path, --export-pages or --export".into())
}
