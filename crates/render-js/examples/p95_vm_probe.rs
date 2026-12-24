//! Deterministic JS-runtime-only throughput probe for compact VM tiers.
//! Build once with `cargo build --release -p render-js --example p95_vm_probe`.
//! Timing excludes DOM construction, prelude, function definition and warmup;
//! every timed invocation runs actual JavaScript and checks an independent
//! Rust numeric oracle. Mode selection is disable-only environment flags.
use std::time::Instant;

use render_html::parse_document;
use render_js::{JsRuntime, JsValue};

const LOOPS: u32 = 50_000;
const OBJECT_LOOPS: u32 = 20_000;

struct Case {
    name: &'static str,
    definition: &'static str,
    oracle: fn(u32) -> f64,
}

fn lcg(seed: u32) -> f64 {
    let mut x = seed;
    for _ in 0..LOOPS {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    }
    f64::from(x)
}

fn fractions(seed: u32) -> f64 {
    let mut sum = f64::from(seed) / 4.0;
    for i in 0..LOOPS {
        sum = sum + f64::from(i % 17) * 0.5 - 3.25;
    }
    sum
}

fn branch(seed: u32) -> f64 {
    let mut x = seed;
    for i in 0..LOOPS {
        x = if i & 1 == 0 {
            x.wrapping_add(i) ^ 0x0001_e240
        } else {
            x.wrapping_sub(i) ^ 0x0009_fbf1
        };
    }
    f64::from(x)
}

fn helper(seed: u32) -> f64 {
    let mut x = seed;
    for i in 0..LOOPS {
        x = (x ^ i).wrapping_add(3);
    }
    f64::from(x)
}

fn object_churn(seed: u32) -> f64 {
    let mut total = 0u32;
    for i in 0..OBJECT_LOOPS {
        total = total
            .wrapping_add(seed.wrapping_add(i))
            .wrapping_add(seed ^ i)
            & 2_147_483_647;
    }
    f64::from(total)
}

fn cases() -> [Case; 6] {
    [
        Case {
            name: "integer_lcg",
            definition: "function bench(seed){let x=seed|0;for(let i=0;i<50000;i++){x=(x*1664525+1013904223)|0;}return x>>>0;}",
            oracle: lcg,
        },
        Case {
            name: "fraction_loop",
            definition: "function bench(seed){let s=seed/4;for(let i=0;i<50000;i++){s=s+(i%17)*0.5-3.25;}return s;}",
            oracle: fractions,
        },
        Case {
            name: "branch_loop",
            definition: "function bench(seed){let x=seed|0;for(let i=0;i<50000;i++){if((i&1)===0){x=(x+i)^123456;}else{x=(x-i)^654321;}}return x>>>0;}",
            oracle: branch,
        },
        Case {
            name: "guarded_fields",
            definition: "function calculate(p,seed){let x=seed|0;for(let i=0;i<50000;i++){x=(x*p.mul+p.add)|0;}return x>>>0;}function bench(seed){return calculate({mul:1664525,add:1013904223},seed);}",
            oracle: lcg,
        },
        Case {
            name: "helper_calls",
            definition: "function mix(a,b){return (a^b)+3;}function bench(seed){let x=seed|0;for(let i=0;i<50000;i++){x=mix(x,i)|0;}return x>>>0;}",
            oracle: helper,
        },
        Case {
            name: "object_churn",
            definition: "function bench(seed){let total=0;for(let i=0;i<20000;i++){const o={a:seed+i,b:seed^i};total=(total+o.a+o.b)&2147483647;}return total;}",
            oracle: object_churn,
        },
    ]
}

fn run_case(case: &Case, samples: u32) {
    let mut dom = parse_document("<!doctype html><p>runtime probe</p>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute(&mut dom, "0;").expect("prelude");
    let start = Instant::now();
    runtime
        .execute(&mut dom, case.definition)
        .expect("definition");
    println!("construct\t{}\t{}", case.name, start.elapsed().as_nanos());

    for sample in 0..=samples {
        let seed = if sample == 0 { 7 } else { 10 + sample };
        let source = format!("bench({seed});");
        let started = Instant::now();
        let outcome = runtime.execute(&mut dom, &source).expect("actual JS");
        let elapsed = started.elapsed().as_nanos();
        let JsValue::Number(value) = outcome.value else {
            panic!("{} returned a non-Number", case.name);
        };
        let expected = (case.oracle)(seed);
        assert_eq!(
            value.to_bits(),
            expected.to_bits(),
            "oracle for {} seed {seed}",
            case.name
        );
        if sample != 0 {
            println!(
                "call\t{}\t{}\t{}\t{}\t{:016x}",
                case.name,
                seed,
                runtime.steps_consumed(),
                elapsed,
                value.to_bits(),
            );
        }
    }
}

fn main() {
    let samples = std::env::args()
        .nth(1)
        .map_or(3, |n| n.parse::<u32>().expect("sample count"));
    assert!((1..=20).contains(&samples));
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            for case in &cases() {
                run_case(case, samples);
            }
        })
        .expect("probe thread")
        .join()
        .expect("probe success");
}
