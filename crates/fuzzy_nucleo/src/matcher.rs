use parking_lot::Mutex;

// Not std's `Mutex`: in a browser, a lock that a worker holds traps the main thread that waits
// for it, while `parking_lot`'s spins there (see the web client's patch of `parking_lot_core`).
static MATCHERS: Mutex<Vec<nucleo::Matcher>> = Mutex::new(Vec::new());

pub const LENGTH_PENALTY: f64 = 0.01;

fn pool_cap() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .max(1)
}

pub fn get_matcher(config: nucleo::Config) -> nucleo::Matcher {
    let mut matchers = MATCHERS.lock();
    match matchers.pop() {
        Some(mut matcher) => {
            matcher.config = config;
            matcher
        }
        None => nucleo::Matcher::new(config),
    }
}

pub fn return_matcher(matcher: nucleo::Matcher) {
    let mut pool = MATCHERS.lock();
    if pool.len() < pool_cap() {
        pool.push(matcher);
    }
}

#[cfg(not(target_family = "wasm"))]
pub fn get_matchers(n: usize, config: nucleo::Config) -> Vec<nucleo::Matcher> {
    let mut matchers: Vec<_> = {
        let mut pool = MATCHERS.lock();
        let available = pool.len().min(n);
        pool.drain(..available)
            .map(|mut matcher| {
                matcher.config = config.clone();
                matcher
            })
            .collect()
    };
    matchers.resize_with(n, || nucleo::Matcher::new(config.clone()));
    matchers
}

#[cfg(not(target_family = "wasm"))]
pub fn return_matchers(matchers: Vec<nucleo::Matcher>) {
    let cap = pool_cap();
    let mut pool = MATCHERS.lock();
    let space = cap.saturating_sub(pool.len());
    pool.extend(matchers.into_iter().take(space));
}
