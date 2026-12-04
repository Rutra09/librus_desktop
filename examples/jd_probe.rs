//! Throwaway probe: run the real Jakdojade client twice and print what comes back.
//! Second call is there to show the cooldown kicking in instead of a retry storm.
//! `cargo run --example jd_probe`

#[tokio::main]
async fn main() {
    let cfg = librus_front::api::jakdojade::load_config().expect("config");
    println!("profile: {:?}", cfg.profile_login);
    println!("device : {}", cfg.device_id);
    let device_before = cfg.device_id.clone();

    for round in 1..=2 {
        let cfg = librus_front::api::jakdojade::load_config().expect("config");
        let mut client = librus_front::api::jakdojade::JakdojadeClient::new(cfg);
        match client.find_route("2026-12-02T07:30:00.000Z").await {
            Ok(r) => println!(
                "[{round}] OK {} -> {} ({} min) [{}] {}",
                r.departure_time, r.arrival_time, r.total_minutes, r.lines_text, r.summary_text
            ),
            Err(e) => println!("[{round}] ERR {e}"),
        }
    }

    let after = librus_front::api::jakdojade::load_config().expect("config");
    println!(
        "device unchanged: {}",
        after.device_id == device_before
    );
    println!("profile after: {:?}", after.profile_login);
}
