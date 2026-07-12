//! Job batching to prevent ARG_MAX overflow.
//!
//! When passing large file lists to shell commands, the total argument length can exceed
//! the operating system's `ARG_MAX` limit, causing "Argument list too long" errors.
//!
//! This module renders the actual run command for each job and only splits jobs whose
//! rendered command exceeds the safe limit. Steps whose commands don't reference
//! `{{files}}` (or render to a small string for any other reason) are left as a
//! single job, even when the underlying file list is large.

use cfg_if::cfg_if;

#[cfg(not(windows))]
use crate::env;
use crate::step_job::StepJob;
use crate::tera;
use std::sync::Arc;
use std::{ffi::OsStr, path::PathBuf};

#[cfg(windows)]
use super::ShellType;
use super::types::Step;

#[cfg(windows)]
const CMD_COMMAND_LINE_LIMIT: usize = 8191;
#[cfg(windows)]
const CMD_COMMAND_LINE_SAFE_LIMIT: usize = CMD_COMMAND_LINE_LIMIT / 2;

#[cfg(windows)]
// CreateProcessW permits 32,767 UTF-16 code units including the terminating NUL.
const CREATE_PROCESS_COMMAND_LINE_SAFE_LIMIT: usize = 32_766 / 2;

#[cfg(unix)]
const POSIX_SAFE_BUFFER: usize = 2048;

#[cfg(unix)]
const UNIX_ARG_UPPER_BOUND: usize = 2 << 20;

const POINTER_SIZE_CONSERVATIVE: usize = 8;

#[cfg(unix)]
fn env_size(key: &OsStr, value: &OsStr) -> usize {
    key.len() + value.len() + 2 + POINTER_SIZE_CONSERVATIVE
}

impl Step {
    fn auto_batch_safe_limit(&self) -> usize {
        cfg_if! {
            if #[cfg(unix)] {
                // Commands run through a shell may exec a second process with the same
                // environment. Keep half of ARG_MAX available for that boundary and for
                // implementation-specific exec accounting.
                ((*env::ARG_MAX) / 2).min(UNIX_ARG_UPPER_BOUND)
            } else if #[cfg(windows)] {
                // cmd.exe supports a maximum of 8KiB, whereas for a Windows process, the
                // command line limit for CreateProcessW is 32KiB including its NUL.
                match self.shell_type() {
                    ShellType::Cmd => CMD_COMMAND_LINE_SAFE_LIMIT,
                    _ => CREATE_PROCESS_COMMAND_LINE_SAFE_LIMIT,
                }
            } else {
                // Use a very conservative guess
                *env::ARG_MAX
            }
        }
    }

    /// Estimates the size of the `{{files}}` template variable expansion.
    ///
    /// Used as a fallback when rendering the run command fails (e.g. the
    /// template references a variable not yet present in the context).
    pub(crate) fn estimate_files_string_size(&self, files: &[PathBuf]) -> usize {
        files
            .iter()
            .map(|f| {
                let path_str = f.to_str().unwrap_or("");
                // Worst-case quoted size: 2x + 2 (quotes), +1 for space separator
                path_str.len() * 2 + 2 + 1
            })
            .sum()
    }

    /// Obtain the tera template context for a hypothetical job containing `files`.
    fn command_tera_environment(
        &self,
        original_job: &StepJob,
        files: &[PathBuf],
        base_tctx: &tera::Context,
    ) -> tera::Context {
        let mut temp = StepJob::new(
            Arc::clone(&original_job.step),
            files.to_vec(),
            original_job.run_type,
        );
        temp.check_first = original_job.check_first;
        if let Some(wi) = original_job.workspace_indicator() {
            temp = temp.with_workspace_indicator(wi.clone());
        }
        temp.tctx(base_tctx)
    }

    #[cfg(unix)]
    fn inherited_env_size(&self) -> usize {
        env::vars_os()
            .map(|(key, value)| {
                if key.to_str().is_some_and(|key| self.env.contains_key(key)) {
                    0
                } else {
                    env_size(key.as_ref(), value.as_ref())
                }
            })
            .sum()
    }

    #[cfg(unix)]
    fn rendered_env_size(&self, tctx: &tera::Context) -> usize {
        self.env
            .iter()
            .map(|(key, value)| {
                // Execution reports a template error before spawning. Retaining the source
                // length here preserves the existing size-estimate fallback for batching.
                let value = tera::render(value, tctx).unwrap_or_else(|_| value.clone());
                env_size(key.as_ref(), value.as_ref())
            })
            .sum()
    }

    #[cfg(unix)]
    fn launcher_argv_size(&self) -> usize {
        self.launcher_args()
            .iter()
            .map(|arg| arg.len() + 1 + POINTER_SIZE_CONSERVATIVE)
            // argv itself has a terminating null pointer.
            .sum::<usize>()
            + POINTER_SIZE_CONSERVATIVE
    }

    #[cfg(windows)]
    fn launcher_command_line_size(&self) -> usize {
        // A separating space before the rendered script is included as well.
        self.launcher_args()
            .iter()
            .map(|arg| arg.encode_utf16().count() + 1)
            .sum()
    }

    fn rendered_command_size(rendered: &str) -> usize {
        cfg_if! {
            if #[cfg(windows)] {
                rendered.encode_utf16().count()
            } else {
                rendered.len()
            }
        }
    }

    /// Render the run command for a hypothetical job containing `files` and return
    /// its platform-relevant length. Returns `None` if rendering fails (e.g.
    /// the template references a variable not in the context).
    fn render_run_command_size(
        &self,
        original_job: &StepJob,
        files: &[PathBuf],
        base_tctx: &tera::Context,
    ) -> Option<usize> {
        let run_cmd = if original_job.check_first {
            self.check_first_cmd().map(|cmd| cmd.script())
        } else {
            self.run_cmd(original_job.run_type)
        }?;
        let run = run_cmd.to_string();
        if run.trim().is_empty() {
            return None;
        }
        let run = if let Some(prefix) = &self.prefix {
            format!("{prefix} {run}")
        } else {
            run
        };

        let tctx = self.command_tera_environment(original_job, files, base_tctx);
        tera::render(&run, &tctx)
            .ok()
            .map(|rendered| Self::rendered_command_size(&rendered))
    }

    fn auto_batch_size(
        &self,
        original_job: &StepJob,
        files: &[PathBuf],
        base_tctx: &tera::Context,
    ) -> usize {
        let command_size = self
            .render_run_command_size(original_job, files, base_tctx)
            .unwrap_or_else(|| self.estimate_files_string_size(files));

        cfg_if! {
            if #[cfg(unix)] {
                let tctx = self.command_tera_environment(original_job, files, base_tctx);
                command_size
                    // The rendered command is the final argv entry passed to `-c`.
                    .saturating_add(1 + POINTER_SIZE_CONSERVATIVE)
                    .saturating_add(self.launcher_argv_size())
                    .saturating_add(self.inherited_env_size())
                    .saturating_add(self.rendered_env_size(&tctx))
                    // envp itself has a terminating null pointer.
                    .saturating_add(POINTER_SIZE_CONSERVATIVE)
                    // POSIX xargs leaves this much room below ARG_MAX.
                    .saturating_add(POSIX_SAFE_BUFFER)
                    // Allow for implementation-specific page rounding.
                    .saturating_add(*env::PAGE_SIZE)
            } else if #[cfg(windows)] {
                command_size
                    .saturating_add(self.launcher_command_line_size())
                    // CreateProcessW counts the terminating NUL as well.
                    .saturating_add(1)
            } else {
                command_size
            }
        }
    }

    /// Automatically batch jobs whose rendered run command would exceed the safe ARG_MAX limit.
    ///
    /// Uses 50% of the effective command-line limit as the safety margin
    /// (accounts for env vars, shell wrappers, and the command itself).
    /// Renders the actual run command with each candidate file subset; if the rendered command
    /// fits, no batching is performed. Otherwise binary-searches the largest batch size whose
    /// rendered command still fits.
    ///
    /// If rendering fails for any reason, falls back to estimating the size of the quoted
    /// file-list expansion — preserves the previous (purely size-based) behavior as a safety net.
    pub(crate) fn auto_batch_jobs(
        &self,
        jobs: Vec<StepJob>,
        base_tctx: &tera::Context,
    ) -> Vec<StepJob> {
        if self.stdin.is_some() {
            // stdin path doesn't pass files via argv; never auto-batch
            return jobs;
        }

        self.auto_batch_jobs_with_limit(jobs, base_tctx, self.auto_batch_safe_limit())
    }

    fn auto_batch_jobs_with_limit(
        &self,
        jobs: Vec<StepJob>,
        base_tctx: &tera::Context,
        safe_limit: usize,
    ) -> Vec<StepJob> {
        let mut batched_jobs = Vec::with_capacity(jobs.len());

        for job in jobs {
            if job.skip_reason.is_some() || job.files.len() <= 1 {
                batched_jobs.push(job);
                continue;
            }

            // Try render-based sizing first; fall back to byte estimation on render failure.
            let full_size = self.auto_batch_size(&job, &job.files, base_tctx);

            if full_size <= safe_limit {
                batched_jobs.push(job);
                continue;
            }

            debug!(
                "{}: auto-batching {} files (rendered size: {} bytes, limit: {} bytes)",
                self.name,
                job.files.len(),
                full_size,
                safe_limit
            );

            let mut start = 0;
            while start < job.files.len() {
                // Find the largest fitting chunk at this position. The old code searched only
                // the first chunk then reused its file count, which could overflow when later
                // paths were longer than the initial paths.
                let mut low = 1;
                let mut high = job.files.len() - start;
                while low < high {
                    let mid = (low + high).div_ceil(2);
                    let test_size =
                        self.auto_batch_size(&job, &job.files[start..start + mid], base_tctx);
                    if test_size <= safe_limit {
                        low = mid;
                    } else {
                        high = mid - 1;
                    }
                }

                let end = start + low.max(1);
                debug!("{}: using batch size of {} files", self.name, end - start);

                let mut new_job = StepJob::new(
                    Arc::clone(&job.step),
                    job.files[start..end].to_vec(),
                    job.run_type,
                );
                // Preserve job-level state that isn't reconstructed by StepJob::new.
                new_job.check_first = job.check_first;
                new_job.skip_reason = job.skip_reason.clone();
                if let Some(wi) = job.workspace_indicator() {
                    new_job = new_job.with_workspace_indicator(wi.clone());
                }
                batched_jobs.push(new_job);
                start = end;
            }
        }

        batched_jobs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::{Pattern, RunType};
    use crate::step_job::StepJob;

    #[test]
    #[cfg(windows)]
    fn cmd_shell_uses_cmd_command_line_limit() {
        let step = Step {
            shell: Some("cmd.exe".parse().unwrap()),
            ..Default::default()
        };

        assert_eq!(step.auto_batch_safe_limit(), CMD_COMMAND_LINE_SAFE_LIMIT);
    }

    #[test]
    fn cmd_shell_auto_batches_below_unix_arg_max() {
        let step = Step {
            name: "test".to_string(),
            shell: Some("cmd.exe".parse().unwrap()),
            check: Some("echo {{files}}".parse().unwrap()),
            ..Default::default()
        };
        let files = (0..50_000)
            .map(|i| {
                PathBuf::from(format!(
                    "directory/with/a/long/path/file_with_a_long_name_{i}.txt"
                ))
            })
            .collect();
        let job = StepJob::new(Arc::new(step.clone()), files, RunType::Check);

        let jobs = step.auto_batch_jobs(vec![job], &tera::Context::default());

        assert!(jobs.len() > 1);
    }

    #[test]
    fn command_context_includes_globs() {
        let step = Step {
            glob: Some(Pattern::Globs(vec!["*.rs".to_string()])),
            ..Default::default()
        };
        let job = StepJob::new(Arc::new(step.clone()), vec![], RunType::Check);

        let tctx = step.command_tera_environment(&job, &[], &tera::Context::default());

        assert_eq!(tera::render("{{globs}}", &tctx).unwrap(), "*.rs");
    }

    #[cfg(unix)]
    #[test]
    fn rendered_environment_size_uses_candidate_file_context() {
        let step = Step {
            env: [("INPUTS".to_string(), "{{files}}".to_string())].into(),
            ..Default::default()
        };
        let files = vec![PathBuf::from("first file.rs"), PathBuf::from("second.rs")];
        let job = StepJob::new(Arc::new(step.clone()), files.clone(), RunType::Check);
        let tctx = step.command_tera_environment(&job, &files, &tera::Context::default());
        let rendered = tera::render("{{files}}", &tctx).unwrap();

        assert_eq!(
            step.rendered_env_size(&tctx),
            "INPUTS".len() + rendered.len() + 2 + POINTER_SIZE_CONSERVATIVE
        );
    }

    #[test]
    fn auto_batch_sizes_each_chunk_for_its_own_paths() {
        let step = Step {
            name: "test".to_string(),
            check: Some("echo {{files}}".parse().unwrap()),
            ..Default::default()
        };
        let long_path = "x".repeat(20_000);
        let files = vec![
            PathBuf::from("a"),
            PathBuf::from("b"),
            PathBuf::from(format!("a{long_path}")),
            PathBuf::from(format!("b{long_path}")),
        ];
        let job = StepJob::new(Arc::new(step.clone()), files.clone(), RunType::Check);
        let tctx = tera::Context::default();
        let safe_limit = step
            .auto_batch_size(&job, &files[2..3], &tctx)
            .max(step.auto_batch_size(&job, &files[3..4], &tctx));

        let jobs = step.auto_batch_jobs_with_limit(vec![job], &tctx, safe_limit);

        assert_eq!(
            jobs.iter().map(|job| job.files.len()).collect::<Vec<_>>(),
            [2, 1, 1]
        );
        assert!(
            jobs.iter()
                .all(|job| { step.auto_batch_size(job, &job.files, &tctx) <= safe_limit })
        );
    }

    #[cfg(windows)]
    #[test]
    fn non_cmd_shell_reserves_createprocess_headroom() {
        let step = Step {
            shell: Some("powershell.exe".parse().unwrap()),
            ..Default::default()
        };

        assert_eq!(
            step.auto_batch_safe_limit(),
            CREATE_PROCESS_COMMAND_LINE_SAFE_LIMIT
        );
    }
}

impl Step {
    /// Check if this step has any file filters configured.
    ///
    /// Used to determine if an empty file list means "no matching files"
    /// versus "run on all files".
    pub(crate) fn has_filters(&self) -> bool {
        self.glob.is_some()
            || self.dir.is_some()
            || self
                .exclude
                .as_ref()
                .is_some_and(|pattern| !pattern.is_empty())
            || self.types.is_some()
    }
}
