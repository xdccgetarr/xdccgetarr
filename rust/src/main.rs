//! XG with the settings of its data folder: see docs/environment.md.

use std::time::Duration;

use xg::Signals;
use xg::log::{Level, log};

// one thread for everything but the start and the writes: XG waits for the network nearly all the time
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    // SAFETY: nothing has started a thread yet
    unsafe { xg::log::set_time_zone() };
    xg::end_on_panic();
    let mut signals = Signals::catch()?;
    let start = tokio::task::spawn_blocking(|| xg::start(&xg::settings::data_folder()));
    let ready = tokio::select! {
        ready = start => ready?,
        // nothing to stop yet
        _ = signals.next() => std::process::exit(1),
    };
    let Some(ready) = ready else {
        let message = "XG waits 5 minutes before it exits, so that a restart does not loop; a stop ends the wait";
        log(Level::Fatal, "Programm", message);
        let _ = tokio::time::timeout(Duration::from_secs(300), signals.next()).await;
        std::process::exit(1);
    };
    xg::run(ready, &mut signals, |_| std::future::pending()).await;
    // not waiting for a thread that hangs at a folder or a name server
    std::process::exit(0)
}
