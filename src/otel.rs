//! Optional OpenTelemetry export. Build with `--features otel` and set
//! OTEL_EXPORTER_OTLP_ENDPOINT (for example http://127.0.0.1:4317).
#[cfg(feature = "otel")]
pub(crate) fn layer<S>() -> Option<impl tracing_subscriber::Layer<S>>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    use opentelemetry::trace::TracerProvider as _;
    std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT")?;
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build()
        .ok()?;
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            opentelemetry_sdk::Resource::builder()
                .with_service_name("soulsteads-router")
                .build(),
        )
        .build();
    let tracer = provider.tracer("soulsteads-router");
    // Keep provider alive for process lifetime; batch exporter flushes on interval.
    std::mem::forget(provider);
    Some(tracing_opentelemetry::layer().with_tracer(tracer))
}

#[cfg(not(feature = "otel"))]
pub(crate) fn layer<S>() -> Option<tracing_subscriber::fmt::Layer<S>>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    None
}
