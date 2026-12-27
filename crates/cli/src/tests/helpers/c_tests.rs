use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::tempdir;

use super::fixtures::root_dir;

/// Compiles and runs a standalone C11 unit test located under `crates/cli/src/tests/c/`.
pub struct CTest {
    sources: Vec<PathBuf>,
    include_dirs: Vec<PathBuf>,
}

impl CTest {
    #[must_use]
    pub fn new(relative_source: &str) -> Self {
        let source = root_dir()
            .join("crates/cli/src/tests/c")
            .join(relative_source);
        Self {
            sources: vec![source],
            include_dirs: Vec::new(),
        }
    }

    #[must_use]
    pub fn include(mut self, dir: impl Into<PathBuf>) -> Self {
        self.include_dirs.push(dir.into());
        self
    }

    pub fn run(self) {
        let temp_dir = tempdir().expect("failed to create temp dir for C test");
        let exe_path = temp_dir
            .path()
            .join(format!("c_test{}", env::consts::EXE_SUFFIX));

        let mut cc_build = cc::Build::new();
        cc_build
            .cargo_metadata(false)
            .cargo_warnings(false)
            .target(env!("BUILD_TARGET"))
            .host(env!("BUILD_TARGET"))
            .opt_level(1)
            .std("c11")
            .warnings(true)
            .extra_warnings(true);

        for dir in &self.include_dirs {
            cc_build.include(dir);
        }

        let compiler = cc_build.get_compiler();
        let mut compile = compiler.to_command();
        if compiler.is_like_msvc() {
            compile.arg(format!("/Fe:{}", exe_path.display()));
            compile.arg(format!(
                "/Fo:{}{}",
                temp_dir.path().display(),
                std::path::MAIN_SEPARATOR
            ));
        } else {
            compile.args([
                "-Wshadow",
                "-Wpedantic",
                "-Werror=incompatible-pointer-types",
                "-Werror=strict-aliasing",
                "-Wstrict-aliasing=2",
            ]);
            compile.arg("-o").arg(&exe_path);
        }
        for source in &self.sources {
            compile.arg(source);
        }

        let compile_output = compile.output().unwrap_or_else(|err| {
            panic!(
                "failed to invoke C compiler for {:?}: {err}",
                display_sources(&self.sources)
            )
        });
        assert!(
            compile_output.status.success(),
            "C test compilation failed for {:?}\ncommand: {}\nstdout:\n{}\nstderr:\n{}",
            display_sources(&self.sources),
            format_command(&compile),
            String::from_utf8_lossy(&compile_output.stdout),
            String::from_utf8_lossy(&compile_output.stderr),
        );

        let mut run = runner_command(&exe_path);
        let run_output = run
            .output()
            .unwrap_or_else(|err| panic!("failed to run C test `{}`: {err}", format_command(&run)));
        assert!(
            run_output.status.success(),
            "C test failed for {:?} (status: {})\ncommand: {}\nstdout:\n{}\nstderr:\n{}",
            display_sources(&self.sources),
            run_output.status,
            format_command(&run),
            String::from_utf8_lossy(&run_output.stdout),
            String::from_utf8_lossy(&run_output.stderr),
        );
    }
}

fn runner_command(exe_path: &Path) -> Command {
    let runner_var = format!(
        "CARGO_TARGET_{}_RUNNER",
        env!("BUILD_TARGET").to_ascii_uppercase().replace('-', "_")
    );
    if let Ok(runner) = env::var(&runner_var) {
        let mut parts = runner.split_whitespace();
        if let Some(program) = parts.next() {
            let mut cmd = Command::new(program);
            cmd.args(parts).arg(exe_path);
            return cmd;
        }
    }
    Command::new(exe_path)
}

fn format_command(cmd: &Command) -> String {
    let mut parts = vec![cmd.get_program().to_string_lossy()];
    parts.extend(cmd.get_args().map(|arg| arg.to_string_lossy()));
    parts.join(" ")
}

fn display_sources(sources: &[PathBuf]) -> Vec<&Path> {
    sources.iter().map(PathBuf::as_path).collect()
}
