mod proxy;

fn main() {
    if let Err(err) = proxy::run() {
        eprintln!("[xcshim] FATAL: {err}");
        std::process::exit(1);
    }
}
