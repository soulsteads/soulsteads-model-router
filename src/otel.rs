//! Optional OpenTelemetry export. Build with `--features otel` and set
//! OTEL_EXPORTER_OTLP_ENDPOINT (for example http://127.0.0.1:4317).
#[cfg(feature = "otel")]
pub(crate) fn layer<S>() -> Option<impl tracing_subscriber::Layer<S>>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    use opentelemetry::trace::TracerProvider as _;
    std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT")?;
    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build()
    {
        Ok(exporter) => exporter,
        Err(error) => {
            // The JSON logger is not installed yet, so report on stderr.
            eprintln!("OpenTelemetry export disabled: could not build the OTLP exporter: {error}");
            return None;
        }
    };
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            opentelemetry_sdk::Resource::builder()
                .with_service_name("soulsteads-router")
                .build(),
        )
        .build();
    // Keep the provider so `shutdown` can flush spans still queued at exit.
    let provider = PROVIDER.get_or_init(|| provider);
    let tracer = provider.tracer("soulsteads-router");
    Some(tracing_opentelemetry::layer().with_tracer(tracer))
}

#[cfg(feature = "otel")]
static PROVIDER: std::sync::OnceLock<opentelemetry_sdk::trace::SdkTracerProvider> =
    std::sync::OnceLock::new();

/// Flushes and stops the span exporter. Call once, as the process exits.
#[cfg(feature = "otel")]
pub(crate) fn shutdown() {
    if let Some(provider) = PROVIDER.get()
        && let Err(error) = provider.shutdown()
    {
        eprintln!("OpenTelemetry shutdown did not flush cleanly: {error}");
    }
}

#[cfg(not(feature = "otel"))]
pub(crate) fn shutdown() {}

#[cfg(not(feature = "otel"))]
pub(crate) fn layer<S>() -> Option<tracing_subscriber::fmt::Layer<S>>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    None
}
