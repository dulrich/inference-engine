use inference_router::{app, catalog, config, generation, healthcheck};
use std::process::ExitCode;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

const USAGE: &str = "usage: inference-router [serve | healthcheck | check-catalog <path> | --check-config [--config P] [--catalog P] [--utility P]]\n\n  serve (default)       run the gateway\n  healthcheck           probe the running gateway; exit 0 when healthy\n  check-catalog <path>  validate a candidate catalog against GATEWAY_CONFIG_PATH (and against the\n                        utility declaration at GATEWAY_UTILITY_PATH when set and non-empty; unset or\n                        empty = no utility file); print the catalog revision\n  --check-config        validate a config + catalog + utility triple together and exit 0/1 (error on\n                        stderr); binds no port, starts no reloader or telemetry, reads no env file.\n                        Defaults: --config GATEWAY_CONFIG_PATH else gateway.config.json; --catalog\n                        GATEWAY_CATALOG_PATH else catalog/catalog.json; --utility GATEWAY_UTILITY_PATH\n                        (unset or --utility '' = no utility file). Credentials are checked against a\n                        placeholder environment: every credential variable the config names\n                        (AUTH_STATIC_API_KEYS, INFERENCE_ROUTER_GATEWAY_KEY, apiKeyEnv, peer\n                        outboundKeyEnv/inboundKeyEnv, client keyEnv) resolves to placeholder-<NAME>; nothing else is set\n  -h, --help            print this usage and exit 0\n\nSignals (serve): SIGTERM/SIGINT drain and exit 0 within 5 s; SIGUSR1 retires the generation\n(stop accepting, finish in-flight requests, exit 0; exit 3 when INFERENCE_ROUTER_RETIRE_DEADLINE_MS\ncut them). Sockets handed over by systemd (LISTEN_FDS) are served instead of HOST/PORT.\n";

fn main() -> ExitCode {
    // Help wins over every subcommand and is answered before any config, key or socket is touched.
    if std::env::args().skip(1).any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    // `--build`/`--version` print the build-time id (build.rs); answered before any I/O.
    if std::env::args()
        .skip(1)
        .any(|a| a == "--build" || a == "--version")
    {
        println!("{}", env!("FLEET_BUILD_ID"));
        return ExitCode::SUCCESS;
    }
    // Static validation: no runtime, listener, reloader or telemetry is created.
    if std::env::args().nth(1).as_deref() == Some("--check-config") {
        return finish(check_config(std::env::args().skip(2).collect()));
    }
    // Before any thread exists: these edit the environment.
    let inherited = generation::take_inherited_listeners();
    generation::capture_notify_socket();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("inference-router: {e}");
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(run(inherited))
}

async fn run(inherited: Vec<std::net::TcpListener>) -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some("healthcheck") => healthcheck::run(&env).await,
        None | Some("serve") => match config::load(&env).and_then(|s| app::state(s, &env)) {
            Ok(state) => {
                let sd = fleetkit::shutdown::install(fleetkit::shutdown::DEFAULT_DRAIN);
                match app::serve_generation(state, sd, inherited, |addr| {
                    eprintln!("inference-router listening on {addr}")
                })
                .await
                {
                    Ok(app::Outcome::Deadline) => {
                        return ExitCode::from(generation::DEADLINE_EXIT)
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        Some("check-catalog") => check_catalog(std::env::args().nth(2)),
        Some(other) => Err(format!(
            "unknown subcommand {other:?}; usage: inference-router [serve|healthcheck|check-catalog <path>|--check-config]"
        )),
    };
    finish(result)
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("inference-router: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Validate a candidate catalog against the static config (and the utility declaration at
/// `GATEWAY_UTILITY_PATH` when set and non-empty) without binding a port; prints the catalog
/// revision on success. Needs only `GATEWAY_CONFIG_PATH` (no gateway or provider keys).
fn check_catalog(path: Option<String>) -> Result<(), String> {
    let path = path.ok_or("usage: inference-router check-catalog <path>")?;
    let providers = config::load_static_providers(&env)?;
    let utility = inference_router::utility::path_from_env(&env);
    let cat = catalog::load_pair(&providers, path.as_ref(), utility.as_deref())?;
    println!("{}", cat.revision);
    Ok(())
}

/// `--check-config [--config P] [--catalog P] [--utility P]` (defaults in `USAGE`).
fn check_config(args: Vec<String>) -> Result<(), String> {
    let mut config = crate::env("GATEWAY_CONFIG_PATH")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "gateway.config.json".into());
    let mut cat = catalog::path_from_env(&env);
    let mut utility = inference_router::utility::path_from_env(&env);
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("--check-config: {flag} needs a value"))?;
        match flag.as_str() {
            "--config" => config = value,
            "--catalog" => cat = value.into(),
            "--utility" if value.trim().is_empty() => utility = None,
            "--utility" => utility = Some(value.into()),
            _ => return Err(format!("--check-config: unknown argument {flag:?}")),
        }
    }
    app::check_config(&config, &cat, utility.as_deref())
}
