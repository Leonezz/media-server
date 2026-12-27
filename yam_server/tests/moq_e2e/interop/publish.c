/* Loopback-only publisher for run.py's fixed-GOP, no-B-frame fixture.
 * imquic supplies all transport framing, including object properties. Its
 * bundled moq-loc-send demo emits MSF draft-01, so this application supplies
 * the draft-02 snapshot and LOC-05 samples through the public API. */
/* imquic_schedule_timer uses the BSD uint typedef. Expose it on glibc
 * even when compiling this example with -std=c11. */
#if defined(__linux__) && !defined(_DEFAULT_SOURCE)
#define _DEFAULT_SOURCE 1
#endif
#include <sys/types.h>
#include <imquic/imquic.h>
#include <imquic/moq.h>
#include <libavformat/avformat.h>
#include <glib.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

static imquic_connection *connection;
static gint state;
static uint64_t requests[3];

static void ready(imquic_connection *c) {
    imquic_connection_ref(c);
    connection = c;
    printf("SETUP ALPN=%s\n", imquic_get_connection_alpn(c));
    g_atomic_int_set(&state, 1);
}

static void accepted(imquic_connection *c, uint64_t id, imquic_moq_request_parameters *p) {
    gint i = g_atomic_int_get(&state) - 1;
    if (i < 0 || i >= 3 || requests[i] != id || (p && p->paused_set && p->paused)) {
        g_atomic_int_set(&state, -1);
        return;
    }
    printf("REQUEST_OK for PUBLISH request=%" PRIu64 "\n", id);
    g_atomic_int_inc(&state);
}

static void rejected(imquic_connection *c, uint64_t id, imquic_moq_request_error_code e, const char *reason,
                     uint64_t interval, GList *details) {
    fprintf(stderr, "PUBLISH rejected request=%" PRIu64 " code=%d\n", id, (int)e);
    g_atomic_int_set(&state, -1);
}

static void gone(imquic_connection *c, uint64_t e, const char *reason) {
    printf("Connection closed code=%" PRIu64 "\n", e);
    g_atomic_int_set(&state, -1);
}

static void checked(int yes, int line) {
    if (!yes) {
        fprintf(stderr, "Publisher failed at line %d, state=%d\n", line, g_atomic_int_get(&state));
        exit(1);
    }
}
#define check(expr) checked((expr), __LINE__)

/* Synchronize with observed receiver progress. The parent owns the timeout. */
static void barrier(const char *stage, const uint64_t totals[2]) {
    printf("%s video=%" PRIu64 " audio=%" PRIu64 "\n", stage, totals[0], totals[1]);
    check(getchar() == '\n');
}

static void wait_for(int target) {
    gint64 deadline = g_get_monotonic_time() + 5 * G_USEC_PER_SEC;
    while (g_atomic_int_get(&state) < target) {
        check(g_atomic_int_get(&state) >= 0 && g_get_monotonic_time() < deadline);
        g_usleep(1000);
    }
}

static void send_object(int track, uint64_t group, uint64_t oid, uint8_t *data, size_t length, GList *props,
                        gboolean fin) {
    /* The first header marks group completion at FIN. An empty final send
     * asks imquic to finish the current stream without another media object. */
    imquic_moq_object obj = {.request_id = requests[track],
                             .track_alias = track + 1,
                             .group_id = group,
                             .object_id = oid,
                             .first_of_subgroup = (oid == 0),
                             .end_of_group = TRUE,
                             .end_of_stream = fin,
                             .delivery = IMQUIC_MOQ_USE_SUBGROUP,
                             .properties = props,
                             .payload = data,
                             .payload_len = length};
    check(imquic_moq_send_object(connection, &obj) == 0);
}

static void publish(int index, const char *name) {
    imquic_moq_namespace ns[] = {
        {(uint8_t *)"yams", 4, &ns[1]}, {(uint8_t *)"live", 4, &ns[2]}, {(uint8_t *)"stream", 6, NULL}};
    imquic_moq_track t = {(uint8_t *)name, strlen(name)};
    imquic_moq_request_parameters params;
    imquic_moq_request_parameters_init_defaults(&params);
    imquic_moq_property dynamic = {.id = IMQUIC_MOQ_PROPERTY_DYNAMIC_GROUPS, .value.number = 1};
    GList *props = index == 1 ? g_list_append(NULL, &dynamic) : NULL;
    requests[index] = imquic_moq_get_next_request_id(connection);
    check(imquic_moq_publish(connection, requests[index], ns, &t, index + 1, &params, props) == 0);
    g_list_free(props);
    wait_for(index + 2);
}

static char *catalog(AVCodecParameters *v, AVCodecParameters *a) {
    return g_strdup_printf(
        "{\"version\":\"draft-02\",\"tracks\":["
        "{\"name\":\"video\",\"packaging\":\"loc\",\"packagingMetadata\":\"streamMapping=group\",\"isLive\":"
        "true,"
        "\"role\":\"video\",\"codec\":\"avc1.%02X%02X%02X\",\"timescale\":1000000,\"width\":%d,\"height\":%d,"
        "\"framerate\":25,\"bitrate\":2000000,\"renderGroup\":1,\"initRef\":\"v\"},"
        "{\"name\":\"audio\",\"packaging\":\"loc\",\"packagingMetadata\":\"streamMapping=group\",\"isLive\":"
        "true,"
        "\"role\":\"audio\",\"codec\":\"opus\",\"timescale\":1000000,\"samplerate\":%d,\"channelConfig\":\"%"
        "d\","
        "\"bitrate\":256000,\"renderGroup\":1,\"initRef\":\"a\"}],"
        "\"initDataList\":[{\"id\":\"v\",\"type\":\"object-property\",\"data\":\"0x0D\"},"
        "{\"id\":\"a\",\"type\":\"object-property\",\"data\":\"0x0F\"}]}",
        v->extradata[1], v->extradata[2], v->extradata[3], v->width, v->height, a->sample_rate,
        a->ch_layout.nb_channels);
}

static void close_group(uint64_t group, uint64_t seq[2]) {
    for (int i = 0; i < 2; i++)
        if (seq[i]) {
            send_object(i + 1, group, seq[i], NULL, 0, NULL, TRUE);
            seq[i] = 0;
        }
}

int main(int argc, char **argv) {
    setbuf(stdout, NULL);
    check(argc == 3);
    AVFormatContext *src = NULL;
    check(avformat_open_input(&src, argv[2], NULL, NULL) == 0 && avformat_find_stream_info(src, NULL) == 0 &&
          src->nb_streams == 2);
    AVCodecParameters *v = src->streams[0]->codecpar, *a = src->streams[1]->codecpar;
    check(v->codec_id == AV_CODEC_ID_H264 && v->extradata_size >= 7 && v->extradata[0] == 1 &&
          a->codec_id == AV_CODEC_ID_OPUS && a->extradata_size >= 19);
    /* The test uses a fresh ephemeral certificate and binds both peers to loopback. */
    check(imquic_init(NULL) == 0);
    imquic_client *client = imquic_create_moq_client(
        "msf-02-probe", IMQUIC_CONFIG_INIT, IMQUIC_CONFIG_TLS_NO_VERIFY, TRUE, IMQUIC_CONFIG_LOCAL_BIND,
        "127.0.0.1", IMQUIC_CONFIG_REMOTE_HOST, "127.0.0.1", IMQUIC_CONFIG_REMOTE_PORT, atoi(argv[1]),
        IMQUIC_CONFIG_SNI, "localhost", IMQUIC_CONFIG_RAW_QUIC, TRUE, IMQUIC_CONFIG_HTTP3_PATH, "/moq",
        IMQUIC_CONFIG_MOQ_VERSION, IMQUIC_MOQ_VERSION_23, IMQUIC_CONFIG_DONE, NULL);
    check(client != NULL);
    imquic_set_moq_ready_cb(client, ready);
    imquic_set_publish_accepted_cb(client, accepted);
    imquic_set_publish_error_cb(client, rejected);
    imquic_set_moq_connection_gone_cb(client, gone);
    imquic_start_endpoint(client);
    wait_for(1);
    publish(0, "catalog");
    publish(1, "video");
    publish(2, "audio");
    char *snapshot = catalog(v, a);
    send_object(0, 0, 0, (uint8_t *)snapshot, strlen(snapshot), NULL, TRUE);
    g_free(snapshot);
    AVPacket *p = av_packet_alloc();
    check(p != NULL);
    uint64_t group = 0, seq[2] = {0}, totals[2] = {0};
    gint64 start = g_get_monotonic_time();
    int result;
    while ((result = av_read_frame(src, p)) == 0) {
        int i = p->stream_index;
        AVStream *s = src->streams[i];
        AVCodecParameters *codec = s->codecpar;
        int64_t pts = av_rescale_q(p->pts, s->time_base, AV_TIME_BASE_Q);
        check(pts >= 0 && p->pts == p->dts && g_atomic_int_get(&state) == 4);
        gint64 wait = start + pts - g_get_monotonic_time();
        if (wait > 0)
            g_usleep(wait);
        if (!i && (p->flags & AV_PKT_FLAG_KEY) && seq[0])
            close_group(group++, seq);
        imquic_moq_property scale = {.id = IMQUIC_MOQ_LOC_TIMESCALE, .value.number = AV_TIME_BASE};
        imquic_moq_property cfg = {
            .id = i ? IMQUIC_MOQ_LOC_AUDIO_CONFIG : IMQUIC_MOQ_LOC_VIDEO_CONFIG,
            .value.data = {.buffer = codec->extradata, .length = codec->extradata_size}};
        imquic_moq_property ts = {.id = IMQUIC_MOQ_LOC_TIMESTAMP, .value.number = pts};
        GList *props = g_list_append(NULL, &scale);
        if (!seq[i])
            props = g_list_append(props, &cfg);
        props = g_list_append(props, &ts);
        send_object(i + 1, group, seq[i]++, p->data, p->size, props, FALSE);
        g_list_free(props);
        av_packet_unref(p);
        totals[i]++;
        /* Bound flight to four frames and their audio even after a long scheduler delay.
         * This keeps the sender inside the live queue budget. */
        if (!i && totals[0] >= 5 && (totals[0] - 5) % 4 == 0) {
            barrier(totals[0] == 5 ? "HISTORY_SENT" : "LIVE_SENT", totals);
            start = g_get_monotonic_time() - pts;
        }
    }
    check(result == AVERROR_EOF);
    close_group(group, seq);
    av_packet_free(&p);
    avformat_close_input(&src);
    barrier("MEDIA_SENT", totals);
    for (int i = 2; i >= 0; i--)
        check(imquic_moq_publish_done(connection, requests[i], IMQUIC_MOQ_PUBDONE_TRACK_ENDED, "complete") ==
              0);
    barrier("DONE_SENT", totals);
    imquic_shutdown_endpoint(client);
    imquic_connection_unref(connection);
    imquic_deinit();
    return 0;
}
