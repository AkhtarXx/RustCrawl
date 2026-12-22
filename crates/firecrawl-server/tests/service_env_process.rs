//! Isolated-process tests for service-owned environment settings: missing,
//! invalid and explicit overrides are resolved in fresh child processes so
//! the process-wide environment registry starts empty each time.

use std::error::Error;
use std::process::Command;
use std::sync::Arc;

use firecrawl_server::service::{
  CoreParts, EnvError, EnvSchema, Extension, RunOptions, ServiceConfig, ServiceError, assert_env,
  create_service, define_env, describe_env, installed_service, run, worker,
};

const PROBE_ENV: &str = "RUSTCRAWL_SVC_PROBE";
const TOKEN: &str = "RUSTCRAWL_SVC_TOKEN";
const PORT: &str = "RUSTCRAWL_SVC_PORT";
const FLAG: &str = "RUSTCRAWL_SVC_FLAG";
const ENDPOINT: &str = "RUSTCRAWL_SVC_ENDPOINT";

fn probe_schema() -> EnvSchema {
  EnvSchema::new()
    .required(TOKEN)
    .port(PORT)
    .bool(FLAG)
    .url(ENDPOINT)
}

/// Runs only when spawned by the parent test with `RUSTCRAWL_SVC_PROBE` set;
/// in a normal test run the probe variable is absent and the test returns
/// immediately.
#[test]
fn env_probe_child() {
  let Ok(mode) = std::env::var(PROBE_ENV) else {
    return;
  };
  let defined = define_env("probe-owner", &probe_schema());
  match mode.as_str() {
    "missing" => {
      let Ok(defined) = defined else {
        panic!("define_env returned early before assert_env");
      };
      assert!(
        defined
          .problems()
          .iter()
          .any(|problem| problem == "probe-owner: RUSTCRAWL_SVC_TOKEN: is required")
      );
      assert!(matches!(defined.get(TOKEN), Err(EnvError::Invalid(_))));
      // The optional variables are unset, not invalid.
      assert_eq!(defined.port(PORT).ok().flatten(), None);
      let error = assert_env()
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
      assert!(error.contains("probe-owner: RUSTCRAWL_SVC_TOKEN: is required"));
      println!("PROBE_OK missing");
    }
    "invalid" => {
      let Ok(defined) = defined else {
        panic!("define_env returned early before assert_env");
      };
      let problems = defined.problems();
      assert!(
        problems
          .iter()
          .any(|problem| problem.contains("RUSTCRAWL_SVC_PORT: must be a port number"))
      );
      assert!(
        problems
          .iter()
          .any(|problem| problem.contains("RUSTCRAWL_SVC_FLAG: must be a boolean"))
      );
      assert!(
        problems
          .iter()
          .any(|problem| problem.contains("RUSTCRAWL_SVC_ENDPOINT: must be an absolute URL"))
      );
      let error = assert_env()
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
      assert!(error.contains("must be a port number"));
      assert!(error.contains("must be a boolean"));
      assert!(error.contains("must be an absolute URL"));
      println!("PROBE_OK invalid");
    }
    "explicit" => {
      let Ok(defined) = defined else {
        panic!("define_env returned early before assert_env");
      };
      assert!(defined.is_valid(), "{:?}", defined.problems());
      assert_eq!(defined.require(TOKEN).ok().as_deref(), Some("secret"));
      assert_eq!(defined.port(PORT).ok().flatten(), Some(4321));
      assert_eq!(defined.bool(FLAG).ok().flatten(), Some(true));
      assert_eq!(
        defined.get(ENDPOINT).ok().flatten().as_deref(),
        Some("https://example.test/")
      );
      assert!(assert_env().is_ok());
      let described = describe_env();
      assert_eq!(
        described.get("probe-owner"),
        Some(&vec![
          ENDPOINT.to_string(),
          FLAG.to_string(),
          PORT.to_string(),
          TOKEN.to_string()
        ])
      );
      println!("PROBE_OK explicit");
    }
    "service-run-env-failure" => {
      // The invalid owner recorded above makes `run` refuse to install or
      // start the role.
      let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
      {
        Ok(runtime) => runtime,
        Err(error) => panic!("runtime: {error}"),
      };
      let service = match create_service(
        ServiceConfig::new()
          .extension(Extension::new("probe").worker("api", worker(|_| async { Ok(()) }))),
        CoreParts::new(Extension::new("core")),
      ) {
        Ok(service) => Arc::new(service),
        Err(error) => panic!("service: {error}"),
      };
      let result = runtime.block_on(run(
        Arc::clone(&service),
        "api",
        "entry",
        RunOptions::default(),
      ));
      assert!(matches!(result, Err(ServiceError::Env(_))));
      assert!(installed_service().is_none());
      println!("PROBE_OK service-run-env-failure");
    }
    _ => {}
  }
}

fn run_probe_child(mode: &str, envs: &[(&str, &str)]) -> Result<String, Box<dyn Error>> {
  let exe = std::env::current_exe()?;
  let mut command = Command::new(exe);
  command.args([
    "--exact",
    "env_probe_child",
    "--nocapture",
    "--test-threads=1",
  ]);
  command
    .env_remove(TOKEN)
    .env_remove(PORT)
    .env_remove(FLAG)
    .env_remove(ENDPOINT)
    .env(PROBE_ENV, mode);
  for (name, value) in envs {
    command.env(name, value);
  }
  let output = command.output()?;
  let stdout = String::from_utf8_lossy(&output.stdout).to_string();
  let stderr = String::from_utf8_lossy(&output.stderr).to_string();
  if !output.status.success() {
    return Err(format!("child {mode} failed:\nstdout: {stdout}\nstderr: {stderr}").into());
  }
  let marker = format!("PROBE_OK {mode}");
  if !stdout.contains(&marker) {
    return Err(format!("child {mode} did not print {marker}:\n{stdout}\n{stderr}").into());
  }
  Ok(stdout)
}

#[test]
fn env_resolution_missing_invalid_and_explicit_overrides_in_isolated_processes()
-> Result<(), Box<dyn Error>> {
  // Missing required variable: definition succeeds with recorded problems,
  // reads fail, assert_env reports it.
  run_probe_child("missing", &[])?;
  // Invalid values: every problem is reported together.
  run_probe_child(
    "invalid",
    &[
      (PORT, "not-a-port"),
      (FLAG, "maybe"),
      (ENDPOINT, "not a url"),
    ],
  )?;
  // Explicit overrides in a clean process resolve and pass assert_env.
  run_probe_child(
    "explicit",
    &[
      (TOKEN, "secret"),
      (PORT, "4321"),
      (FLAG, "yes"),
      (ENDPOINT, "https://example.test"),
    ],
  )?;
  // A service run in a process with an invalid owner refuses to install.
  run_probe_child("service-run-env-failure", &[(PORT, "99999")])?;
  Ok(())
}
