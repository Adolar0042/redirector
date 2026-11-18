use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use rand::RngExt as _;
use rand::prelude::IndexedRandom as _;
use redirector::config::{AppConfig, AppState};
use redirector::{get_bang, resolve, update_bangs};
use tracing::{Level, error};

fn generate_random_query() -> String {
    let bang_commands = [
        "!g",
        "!w",
        "!yt",
        "!gh",
        "!so",
        "!maps",
        "!reddit",
        "!images",
        "!translate",
        "",
    ];
    let words = [
        "rust",
        "cargo",
        "benchmark",
        "performance",
        "async",
        "error",
        "lock",
        "cache",
        "&state",
        "update",
        "regex",
        "network",
        "query",
        "thread",
        "sync",
        "!!!!!!!!!!!",
    ];

    let mut rng = rand::rng();
    let include_bang: bool = rng.random_bool(0.5);
    if include_bang {
        // Choose a bang command from the array.
        let bang = bang_commands.choose(&mut rng).unwrap();
        let num_words = rng.random_range(2..=5);
        let mut selected_words: Vec<&str> = words.sample(&mut rng, num_words).copied().collect();
        // Insert bang into a random position.
        let insert_index = rng.random_range(0..=selected_words.len());
        selected_words.insert(insert_index, bang);
        selected_words.join(" ")
    } else {
        let num_words = rng.random_range(2..=5);
        let selected_words: Vec<&str> = words.sample(&mut rng, num_words).copied().collect();
        selected_words.join(" ")
    }
}

fn create_state() -> AppState {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let state = AppState::new(AppConfig::default());
        if let Err(e) = update_bangs(&state, false).await {
            error!("Failed to update bangs: {e}");
        }
        state
    })
}

fn benchmark_resolve(c: &mut Criterion) {
    let state = create_state();

    c.bench_function("resolve plain query", |b| {
        b.iter(|| resolve(&state, "just a regular search query"));
    });
    c.bench_function("resolve query with bang", |b| {
        b.iter(|| resolve(&state, "!gh just a regular search query"));
    });
    c.bench_function("resolve random generated query", |b| {
        b.iter_batched(
            generate_random_query,
            |query| resolve(&state, &query),
            BatchSize::SmallInput,
        );
    });
}

fn benchmark_get_bang(c: &mut Criterion) {
    c.bench_function("get bang", |b| {
        b.iter_batched(
            generate_random_query,
            |query| {
                let _ = get_bang(&query);
            },
            BatchSize::SmallInput,
        );
    });
}

fn custom_criterion() -> Criterion {
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(std::io::stderr)
        .init();

    Criterion::default().sample_size(10_000)
}

criterion_group! {
    name = benches;
    config = custom_criterion();
    targets = benchmark_resolve, benchmark_get_bang
}
criterion_main!(benches);
