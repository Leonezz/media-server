/* Remux only the subscriber dump from verify.py. It contains an LE u32
 * width, height, rate and channel count, then length-prefixed AVC/Opus
 * configuration and individual timed packets. No access to the input MP4. */
#include <libavformat/avformat.h>
#include <libavutil/channel_layout.h>
#include <libavutil/intreadwrite.h>
#include <libavutil/mathematics.h>
#include <libavutil/mem.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static void checked(int rc, int line) {
    if (rc < 0) {
        fprintf(stderr, "FFmpeg remux failed at line %d: %s\n", line, av_err2str(rc));
        exit(1);
    }
}
#define OK(expr) checked((expr), __LINE__)

static FILE *f;
static void read_exact(void *p, size_t n) {
    if (fread(p, 1, n, f) != n)
        abort();
}

static uint32_t u32(void) {
    uint8_t bytes[4];
    read_exact(bytes, sizeof(bytes));
    return AV_RL32(bytes);
}

static int64_t i64(void) {
    uint8_t bytes[8];
    read_exact(bytes, sizeof(bytes));
    return AV_RL64(bytes);
}

int main(int argc, char **argv) {
    if (argc != 3 || !(f = fopen(argv[1], "rb")))
        return 2;
    AVFormatContext *oc = NULL;
    OK(avformat_alloc_output_context2(&oc, NULL, NULL, argv[2]));
    AVStream *st[2];
    st[0] = avformat_new_stream(oc, NULL);
    st[1] = avformat_new_stream(oc, NULL);
    if (!st[0] || !st[1])
        return 3;
    AVCodecParameters *v = st[0]->codecpar, *a = st[1]->codecpar;
    v->codec_type = AVMEDIA_TYPE_VIDEO;
    v->codec_id = AV_CODEC_ID_H264;
    v->width = u32();
    v->height = u32();
    a->codec_type = AVMEDIA_TYPE_AUDIO;
    a->codec_id = AV_CODEC_ID_OPUS;
    a->sample_rate = u32();
    a->frame_size = a->sample_rate / 50;
    av_channel_layout_default(&a->ch_layout, u32());
    st[0]->time_base = (AVRational){1, 1000000};
    st[1]->time_base = (AVRational){1, a->sample_rate};
    for (int i = 0; i < 2; i++) {
        AVCodecParameters *p = st[i]->codecpar;
        uint32_t n = u32();
        if (n > 65535)
            abort();
        p->extradata_size = n;
        p->extradata = av_mallocz(n + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!p->extradata)
            return 4;
        read_exact(p->extradata, n);
    }
    OK(avio_open(&oc->pb, argv[2], AVIO_FLAG_WRITE));
    OK(avformat_write_header(oc, NULL));
    AVPacket *pkt = av_packet_alloc();
    if (!pkt)
        return 5;
    int idx;
    while ((idx = fgetc(f)) != EOF) {
        if (idx > 1)
            abort();
        int64_t pts = i64();
        uint32_t duration = u32(), key = u32(), n = u32();
        if (n > 1048576)
            abort();
        OK(av_new_packet(pkt, n));
        read_exact(pkt->data, n);
        pkt->stream_index = idx;
        pkt->dts = pkt->pts = pts;
        pkt->duration = duration;
        pkt->flags = key ? AV_PKT_FLAG_KEY : 0;
        av_packet_rescale_ts(pkt, (AVRational){1, 1000000}, st[idx]->time_base);
        OK(av_interleaved_write_frame(oc, pkt));
        av_packet_unref(pkt);
    }
    if (ferror(f))
        return 6;
    OK(av_write_trailer(oc));
    OK(avio_closep(&oc->pb));
    av_packet_free(&pkt);
    avformat_free_context(oc);
    fclose(f);
    return 0;
}
