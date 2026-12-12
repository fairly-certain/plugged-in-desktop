//! Headless Linux Seat v2 exercise. See docs/seat-v2-synthetic.md.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod metrics;
#[cfg(target_os = "linux")]
mod quality;
#[cfg(target_os = "linux")]
mod recovery;
#[cfg(target_os = "linux")]
mod steady;

#[cfg(target_os = "linux")]
#[tokio::main(worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    linux::run().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("seat_v2_synthetic requires Linux");
    std::process::exit(2);
}
