//! Very light project inspection: marker files at the project root and the
//! current directory, no recursive scan, no source contents.

use std::path::{Path, PathBuf};

pub struct ProjectContext {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub is_git: bool,
    pub languages: Vec<String>,
    pub frameworks: Vec<String>,
    pub markers: Vec<String>,
}

/// Project root = nearest ancestor containing `.git`, else the cwd.
pub fn project_root(cwd: &Path) -> (PathBuf, bool) {
    for dir in cwd.ancestors() {
        if dir.join(".git").exists() {
            return (dir.to_path_buf(), true);
        }
    }
    (cwd.to_path_buf(), false)
}

const MARKERS: &[(&str, &str)] = &[
    ("Cargo.toml", "Rust"),
    ("package.json", "JavaScript/TypeScript"),
    ("tsconfig.json", "TypeScript"),
    ("pyproject.toml", "Python"),
    ("requirements.txt", "Python"),
    ("setup.py", "Python"),
    ("go.mod", "Go"),
    ("pom.xml", "Java"),
    ("build.gradle", "Java/Kotlin"),
    ("build.gradle.kts", "Kotlin"),
    ("Gemfile", "Ruby"),
    ("composer.json", "PHP"),
    ("mix.exs", "Elixir"),
    ("pubspec.yaml", "Dart/Flutter"),
    ("CMakeLists.txt", "C/C++"),
    ("Makefile", ""),
    ("Dockerfile", ""),
    ("docker-compose.yml", ""),
];

/// (file, needle, framework) — looked up in the first 64 KiB of the manifest.
const FRAMEWORKS: &[(&str, &str, &str)] = &[
    ("package.json", "\"react\"", "React"),
    ("package.json", "\"next\"", "Next.js"),
    ("package.json", "\"vue\"", "Vue"),
    ("package.json", "\"svelte\"", "Svelte"),
    ("package.json", "\"@angular/core\"", "Angular"),
    ("package.json", "\"express\"", "Express"),
    ("package.json", "\"electron\"", "Electron"),
    ("Cargo.toml", "tokio", "Tokio"),
    ("Cargo.toml", "axum", "Axum"),
    ("Cargo.toml", "actix-web", "Actix"),
    ("Cargo.toml", "bevy", "Bevy"),
    ("Cargo.toml", "tauri", "Tauri"),
    ("Cargo.toml", "[workspace]", "Cargo workspace"),
    ("pyproject.toml", "django", "Django"),
    ("pyproject.toml", "fastapi", "FastAPI"),
    ("pyproject.toml", "flask", "Flask"),
    ("pyproject.toml", "torch", "PyTorch"),
    ("requirements.txt", "django", "Django"),
    ("requirements.txt", "fastapi", "FastAPI"),
    ("requirements.txt", "flask", "Flask"),
    ("requirements.txt", "torch", "PyTorch"),
    ("pom.xml", "spring", "Spring"),
    ("build.gradle", "android", "Android"),
    ("build.gradle.kts", "android", "Android"),
];

fn head(path: &Path) -> String {
    use std::io::Read;
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(64 * 1024).read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).to_ascii_lowercase()
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    if !s.is_empty() && !v.iter().any(|x| x == s) {
        v.push(s.to_string());
    }
}

pub fn inspect(cwd: &Path) -> ProjectContext {
    let (root, is_git) = project_root(cwd);
    let mut ctx = ProjectContext {
        root: root.clone(),
        cwd: cwd.to_path_buf(),
        is_git,
        languages: vec![],
        frameworks: vec![],
        markers: vec![],
    };
    let mut dirs = vec![root.clone()];
    if cwd != root {
        dirs.push(cwd.to_path_buf());
    }
    for dir in &dirs {
        for (file, lang) in MARKERS {
            if dir.join(file).is_file() {
                push_unique(&mut ctx.markers, file);
                push_unique(&mut ctx.languages, lang);
            }
        }
        for (file, needle, fw) in FRAMEWORKS {
            let p = dir.join(file);
            if p.is_file() && head(&p).contains(needle) {
                push_unique(&mut ctx.frameworks, fw);
            }
        }
    }
    ctx
}

impl ProjectContext {
    /// Compact summary sent to the selector (no paths outside the project, no contents).
    pub fn summary(&self) -> String {
        let rel = self.cwd.strip_prefix(&self.root).ok().map(|p| p.display().to_string());
        let list = |v: &Vec<String>| if v.is_empty() { "unknown".to_string() } else { v.join(", ") };
        format!(
            "languages: {}; frameworks: {}; markers: {}; git: {}; subdir: {}",
            list(&self.languages),
            list(&self.frameworks),
            list(&self.markers),
            if self.is_git { "yes" } else { "no" },
            match rel.as_deref() {
                Some("") | None => ".".to_string(),
                Some(r) => r.to_string(),
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_rust_tokio() {
        let d = std::env::temp_dir().join(format!("sr-ctx-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join("Cargo.toml"), "[dependencies]\ntokio = \"1\"\n").unwrap();
        let ctx = inspect(&d);
        assert_eq!(ctx.languages, vec!["Rust"]);
        assert_eq!(ctx.frameworks, vec!["Tokio"]);
        assert!(ctx.summary().contains("git: yes"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
