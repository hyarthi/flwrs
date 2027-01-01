//! One axis of a vibration measurement: its statistics and the closest of
//! 500 known fault signatures (as `analysis/analysis.js`).

use clap::Parser;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::{Field, FieldValue, PluginPayload, field_value::Value};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::schema::rules;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::{Handler, Transform};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use std::f64::consts::PI;
use std::sync::Arc;

const N: usize = 1024;
const BINS: usize = N / 2;

#[derive(Parser)]
struct Args {
    #[command(flatten)]
    bootstrap: flwrs_plugin::cli::Bootstrap,
    #[arg(long)]
    axis: String,
}

#[derive(Clone)]
struct Spectrum {
    axis: String,
    references: Arc<Vec<[f64; BINS]>>,
}

fn references() -> Vec<[f64; BINS]> {
    (0..500)
        .map(|j| {
            let (centre, width) = (((j * 37) % BINS) as f64, (4 + j % 13) as f64);
            let mut r: [f64; BINS] =
                std::array::from_fn(|k| (-((k as f64 - centre) / width).powi(2)).exp());
            let sum: f64 = r.iter().sum();
            r.iter_mut().for_each(|x| *x /= sum);
            r
        })
        .collect()
}

/// RMS, kurtosis, the closest signature and its distance.
fn analyse(samples: &[i32; N], references: &[[f64; BINS]]) -> (f64, f64, i64, f64) {
    let n = N as f64;
    let mean = samples.iter().map(|&s| f64::from(s)).sum::<f64>() / n;
    let (mut re, mut im) = ([0f64; N], [0f64; N]);
    let (mut m2, mut m4) = (0.0, 0.0);
    for (i, &s) in samples.iter().enumerate() {
        let d = f64::from(s) - mean;
        m2 += d * d;
        m4 += d * d * d * d;
        let r = i.reverse_bits() >> (usize::BITS - N.trailing_zeros());
        re[r] = d * (0.5 - 0.5 * (2.0 * PI * i as f64 / n).cos());
    }
    let mut size = 2;
    while size <= N {
        let half = size / 2;
        for j in 0..half {
            let (wi, wr) = (-2.0 * PI * j as f64 / size as f64).sin_cos();
            for a in (j..N).step_by(size) {
                let b = a + half;
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                (re[a], im[a]) = (re[a] + tr, im[a] + ti);
            }
        }
        size *= 2;
    }
    let mut q: [f64; BINS] = std::array::from_fn(|k| re[k] * re[k] + im[k] * im[k]);
    let sum: f64 = q.iter().sum();
    q.iter_mut().for_each(|x| *x /= sum);
    let (mut nearest, mut distance) = (0, f64::INFINITY);
    for (j, r) in references.iter().enumerate() {
        let d: f64 = q.iter().zip(r).map(|(a, b)| (a - b) * (a - b)).sum();
        if d < distance {
            (nearest, distance) = (j as i64, d);
        }
    }
    ((m2 / n).sqrt(), n * m4 / (m2 * m2), nearest, distance)
}

fn schema(json: &str) -> SchemaDefinition {
    rules::parse_json(json).expect("a valid schema file").into()
}

impl Transform for Spectrum {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_in_schema(schema(include_str!("../schema/in.json")))
            .with_out_schema(schema(include_str!("../schema/out.json"))))
    }

    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        self.handle(event)
    }

    fn handler(&self) -> Option<Handler> {
        let this = self.clone();
        Some(Arc::new(move |event| this.handle(event)))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
}

impl Spectrum {
    fn handle(&self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        let mut fields = event.payload.fields;
        let axes: &[&str] = match self.axis.as_str() {
            "all" => &["x", "y", "z"],
            axis => &[axis],
        };
        let mut result = (0.0, 0.0, 0, 0.0);
        for axis in axes {
            let samples = fields
                .iter()
                .find(|f| f.key == *axis)
                .and_then(|f| f.value.as_ref()?.value.as_ref());
            let Some(Value::PackedI32(samples)) = samples else {
                return Err(TransformError::new("the event has no samples"));
            };
            let samples = samples
                .values
                .as_slice()
                .try_into()
                .map_err(|_| TransformError::new("not 1024 samples"))?;
            let (rms, kurtosis, nearest, distance) = analyse(samples, &self.references);
            result = (rms, kurtosis.max(result.1), nearest, distance + result.3);
        }
        let (rms, kurtosis, nearest, distance) = result;
        fields.retain(|f| matches!(f.key.as_str(), "device" | "t" | "v"));
        let field = |key: &str, value| Field {
            key: key.into(),
            value: Some(FieldValue { value: Some(value) }),
        };
        fields.extend([
            field("rms", Value::F64(rms)),
            field("kurtosis", Value::F64(kurtosis)),
            field("nearest", Value::I64(nearest)),
            field("distance", Value::F64(distance)),
        ]);
        Ok(vec![PluginPayload { fields }])
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    )
    .with_max_concurrent(args.bootstrap.threads.unwrap_or(1));
    let plugin = Spectrum {
        axis: args.axis,
        references: Arc::new(references()),
    };
    flwrs_plugin::rt::runtime(args.bootstrap.threads)?.block_on(async {
        TransformRunner::initialize(plugin, config)
            .await?
            .run()
            .await?;
        Ok(())
    })
}
