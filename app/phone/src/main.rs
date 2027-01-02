//! The stand-in portal by itself, for the test on a simulated iPhone:
//! `teumi-app-phone <port>`.

fn main() {
    let port = std::env::args().nth(1).and_then(|port| port.parse().ok()).unwrap_or(0);
    let portal = teumi_app_phone::Portal::open_at(port, true);
    println!("{}", portal.address);
    let mut said = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let seen = teumi_app_phone::lock(&portal.seen);
        for request in &seen.requests[said..] {
            println!("{}", request.split(' ').take(2).collect::<Vec<_>>().join(" "));
        }
        said = seen.requests.len();
    }
}
