use std::{path::PathBuf, sync::LazyLock};

use clap::Parser;
use colored::Colorize;

use crate::config::CLEWDR_CONFIG;

pub mod api;
pub mod claude_code_state;
pub mod claude_web_state;
pub mod config;
pub mod error;
pub mod middleware;
pub mod providers;
pub mod router;
pub mod services;
pub mod types;
pub mod utils;

pub const IS_DEBUG: bool = cfg!(debug_assertions);
pub static IS_DEV: LazyLock<bool> = LazyLock::new(|| std::env::var("CARGO_MANIFEST_DIR").is_ok());

pub static VERSION_INFO: LazyLock<String> = LazyLock::new(|| {
    format!(
        "v{}\nprofile: {}\nmode: {}\nno_fs: {}",
        env!("CARGO_PKG_VERSION"),
        if IS_DEBUG { "debug" } else { "release" },
        if *IS_DEV { "dev" } else { "prod" },
        if CLEWDR_CONFIG.load().no_fs {
            "true"
        } else {
            "false"
        }
    )
});

/// Returns version info with colors for terminal output
pub fn version_info_colored() -> String {
    format!(
        "v{}\nprofile: {}\nmode: {}\nno_fs: {}",
        env!("CARGO_PKG_VERSION"),
        if IS_DEBUG {
            "debug".yellow()
        } else {
            "release".green()
        },
        if *IS_DEV {
            "dev".yellow()
        } else {
            "prod".green()
        },
        if CLEWDR_CONFIG.load().no_fs {
            "true".yellow()
        } else {
            "false".green()
        }
    )
}

pub const FIG: &str = r"
    //   ) )                                    //   ) ) 
   //        //  ___                   ___   / //___/ /  
  //        // //___) ) //  / /  / / //   ) / / ___ (    
 //        // //       //  / /  / / //   / / //   | |    
((____/ / // ((____   ((__( (__/ / ((___/ / //    | |    
";

/// Reverse Proxy API for Claude
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[cfg(feature = "portable")]
    #[arg(short, long)]
    /// Show where to update the Windows desktop app
    pub update: bool,
    #[arg(short, long)]
    /// load cookie from file
    pub file: Option<PathBuf>,
    /// Alternative config file
    #[arg(short, long)]
    pub config: Option<PathBuf>,
    #[arg(short, long)]
    /// Alternative log directory
    pub log_dir: Option<PathBuf>,
}

/// Embedded HTTP server for the single-file window: same router and port as the `clover` binary,
/// started inside the window process.
///
/// # Errors
/// Returns an error when binding or serving the configured socket fails.
pub async fn serve() -> Result<(), crate::error::ClewdrError> {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::sink)
        .try_init();
    let addr = CLEWDR_CONFIG.load().address();
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let builder = crate::router::RouterBuilder::new();
    api::desktop::start(builder.cookie_pool.clone());
    let router = builder.with_default_setup().build();
    axum::serve(listener, router).await?;
    Ok(())
}
