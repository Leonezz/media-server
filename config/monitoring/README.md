# YAMS External Monitoring Stack (Prometheus + Grafana + Jaeger OTLP)

This directory provides a turnkey local observability stack pre-wired for **YAMS Server (`yam_server`)** and its optional Studio browser console:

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

## 3. Unified CLI / Config / Environment Overrides

All server and observability parameters follow **`CLI Flag` > `Environment Variable` > `Config File (config.ini)` > `Default`**:

| Parameter | CLI Flag | Environment Variable | `[config.ini]` Key |
| --- | --- | --- | --- |
| Config file | `-c, --config <FILE>` | `YAM_CONFIG` | — |
| Log level | `--log-level <LEVEL>` | `YAM_LOG_LEVEL` | `[logger] level` |
| Log directory | `--log-dir <DIR>` | `YAM_LOG_DIR` | `[logger] dir` |
| Ports | `--rtmp-port` / `--http-port` / `--rtsp-port` / `--webrtc-port` | `YAM_RTMP_PORT` / `YAM_HTTP_PORT` / `YAM_RTSP_PORT` / `YAM_WEBRTC_PORT` | `[<proto>_server] port` |
| WebRTC candidates / STUN | `--webrtc-candidate-ips` / `--webrtc-ice-servers` | `YAM_WEBRTC_CANDIDATE_IPS` / `YAM_WEBRTC_ICE_SERVERS` | `[webrtc_server] candidate_ips / ice_servers` |
| Enable OTLP | `--otlp-enable <BOOL>` | `YAM_OTLP_ENABLE` (or `OTEL_SDK_DISABLED=true`) | `[observability] otlp_enable` |
| OTLP endpoint | `--otlp-endpoint <URL>` / `--otlp-base-endpoint <URL>` | `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_ENDPOINT` | `[observability] otlp_endpoint` |
| OTLP service name | `--otlp-service-name <NAME>` | `OTEL_SERVICE_NAME` | `[observability] service_name` |
| Prometheus / Grafana / Jaeger URLs | `--prometheus-url` / `--grafana-url` / `--grafana-embed-url` / `--jaeger-url` | `YAM_PROMETHEUS_URL` / `YAM_GRAFANA_URL` / `YAM_GRAFANA_EMBED_URL` / `YAM_JAEGER_URL` | `[observability] prometheus_url / grafana_url / grafana_embed_url / jaeger_url` |

The OTLP exporter supports HTTP. A base endpoint keeps its path prefix and appends `/v1/traces`. A traces endpoint takes precedence within the same source. Userinfo and fragments are rejected. Query parameters go to the collector and are omitted from service discovery.

Use `YAM_<PROTOCOL>_<FIELD>` for protocol settings, for example `YAM_RTMP_CHUNK_SIZE=4096`. Explicit flags override environment variables, which override file values and built-in defaults.
