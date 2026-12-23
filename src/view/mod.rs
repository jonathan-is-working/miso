//! `miso view`: look at PDFs, pictures, markdown, tables, source and folders without leaving the
//! terminal, and the non-interactive exports other parts of Miso use to show them inline.

mod app;
mod csv;
mod kind;
mod kitty;
mod md;
mod pdf;

use crate::sessions;
use clap::Args;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Args, Debug, Default)]
pub struct ViewArgs {
    /// File or folder to view; `path:N` (or `path#L12`) opens at line N, or page N of a PDF
    #[arg(value_name = "PATH[:N]")]
    pub target: Option<String>,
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

pub use kitty::is_kitty;

#[cfg(test)]
pub use kind::tmp as tmp_dir;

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
    let target = args.target.ok_or("nothing to view: give a path, --export-pages or --export")?;
    let (path, at) = kind::split_target(&target);
    if !path.exists() {
        return Err(format!("{}: no such file or folder", path.display()));
    }
    let kind = kind::detect(&path);
    let graphic = matches!(kind, kind::Kind::Pdf | kind::Kind::Png | kind::Kind::Image);
    let tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if graphic && !kitty::is_kitty() {
        println!(
            "{}: needs a kitty terminal to show a {}. Use `miso view --export{} {} --dir <dir>` to get PNG files.",
            path.display(),
            if kind == kind::Kind::Pdf { "PDF" } else { "picture" },
            if kind == kind::Kind::Pdf { "-pages" } else { "" },
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let cache_root = sessions::default_dir().join("view-cache");
    pdf::prune_cache(&cache_root, pdf::CACHE_MAX_AGE, pdf::CACHE_MAX_BYTES);
    let width = ratatui::crossterm::terminal::size().map(|s| s.0 as usize).unwrap_or(100).saturating_sub(2);
    let loaded = app::load(&path, at, &tools, &cache_root, width)?;
    if !tty {
        println!("{}", app::dump(&loaded.content, &path));
        return Ok(ExitCode::SUCCESS);
    }
    app::run_tui(path, loaded, tools, cache_root)?;
    Ok(ExitCode::SUCCESS)
}
