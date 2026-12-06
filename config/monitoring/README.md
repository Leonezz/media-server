# YAMS External Monitoring Stack (Prometheus + Grafana + Jaeger OTLP)

This directory provides a turnkey local observability stack pre-wired for **YAMS (`yam_server`)** and **YAMS Studio**:

- **Prometheus (`:9090`)**: Scrapes `host.docker.internal:8000/metrics` every `5s` with CORS enabled (`--web.cors.origin=.*`) for Studio's PromQL workbench.
- **Jaeger All-in-One (`:16686` UI / `:4318` OTLP HTTP / `:4317` OTLP gRPC)**: Receives OpenTelemetry traces from `yam_server` (`--features otlp`) and supports `?uiEmbed=v0` iframe embedding inside Studio.
- **Grafana (`:3000`)**: Pre-provisioned with Prometheus + Jaeger datasources, anonymous viewer access, `GF_SECURITY_ALLOW_EMBEDDING=true`, and the **YAMS Media Server (`uid: yams-overview`)** dashboard.

## 1. Start Monitoring Containers

```bash
docker compose -f config/monitoring/docker-compose.yml up -d
```

Stop containers:

```bash
docker compose -f config/monitoring/docker-compose.yml down
```

## 2. Build & Run `yam_server` with Optional Compile-Time Flags

```bash
# Enable BOTH CPU profiling (`cpu-stats` + `pprof` + `fxprof`) AND OpenTelemetry (`otlp`):
RUSTFLAGS="-C force-frame-pointers=yes" cargo run --bin yam_server --features full-observability -- --config config/config.example.ini

# Or enable individually:
cargo run --bin yam_server --features otlp -- --config config/config.example.ini
RUSTFLAGS="-C force-frame-pointers=yes" cargo run --bin yam_server --features cpu-profiling -- --config config/config.example.ini
```
