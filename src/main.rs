#[tokio::main]
async fn main() {
    porch::process::keep_std_handles_private();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let notice = porch::update::Notice::start(&args);
    let result = porch::cli::run().await;
    if let Some(notice) = notice {
        notice.finish();
    }
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            use porch::style::{self, Stream::Stderr};
            eprintln!("{} {error:#}", style::red(Stderr, "porch:"));
            std::process::exit(
                error
                    .downcast_ref::<porch::integrations::ExternalExit>()
                    .map(|e| e.0)
                    .unwrap_or(1),
            );
        }
    }
}
