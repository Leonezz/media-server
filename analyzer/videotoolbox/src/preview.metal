// Native component textures. Program and Components are mirrored in surface.rs.
// Quantize only once, after display conversion. This kernel never writes any
// sample, probe or reference back to a decoder.
#include <metal_stdlib>
using namespace metal;

enum Components : uint { Yuv = 0, Yuva = 1, Gbr = 2 };

struct Program {
    uint4 output; // width, height, depth, mapping
    uint4 input;  // horizontal and vertical chroma shift, full range, Components
    int4 chroma;  // fixed-point Rv, Gu, Gv, Bu from YuvMatrix
    float4 luma;  // Kr, Kb, reserved, reserved
};

static float3 matrix_rgb(int3 code, constant Program &p) {
    int shift = int(p.output.z) - 8;
    bool full = p.input.z != 0;
    int y = full ? 256 * code.x : 298 * max(0, code.x - (16 << shift));
    int u = code.y - (128 << shift);
    int v = code.z - (128 << shift);
    int4 k = p.chroma;
    int3 sums = y + int3(k.x * v, -k.y * u - k.z * v, k.w * u);
    if (full && shift > 0) {
        int base = ((1 << p.output.z) - 1) * 256;
        return float3((sums * 255 + base / 2) / base);
    }
    return float3((sums + (128 << shift)) >> p.output.z);
}

static float3 nonlinear_rgb(float3 code, constant Program &p) {
    float step = float(1 << (p.output.z - 8));
    float peak = float((1 << p.output.z) - 1);
    bool full = p.input.z != 0;
    float y = full ? code.x / peak : (code.x - 16 * step) / (219 * step);
    float2 uv = (code.yz - 128 * step) / (full ? peak : 224 * step);
    float kr = p.luma.x, kb = p.luma.y;
    float r = y + 2 * (1 - kr) * uv.y;
    float b = y + 2 * (1 - kb) * uv.x;
    return saturate(float3(r, (y - kr * r - kb * b) / (1 - kr - kb), b));
}

constant float3 bt2020 = float3(0.2627f, 0.6780f, 0.0593f);

// BT.2100, reference black 0, peak 1000 cd/m².
static float3 pq(float3 v) {
    float3 t = pow(v, 32.f / 2523.f);
    float3 a = max(0.f, t - 3424.f / 4096.f) / (2413.f / 128.f - 2392.f / 128.f * t);
    return saturate(10.f * pow(a, 16384.f / 2610.f));
}

static float3 hlg(float3 v) {
    const float a = 0.17883277f, b = 1 - 4 * a, c = 0.5f - a * log(4 * a);
    float3 scene = select((exp((v - c) / a) + b) / 12, v * v / 3, v <= 0.5f);
    return scene * pow(dot(scene, bt2020), 0.2f);
}

// BT.2446-1 Method A, tables 2 and 3. Keep the CPU path as an independent
// reference for the transfer, chroma correction and D65 primary conversions.
static float3 tone_map(float3 light) {
    float3 gamma = pow(light, 1.f / 2.4f);
    float y = dot(gamma, bt2020);
    if (y <= 0) return float3(0);
    const float h = 32 * pow(0.1f, 1.f / 2.4f);
    const float s = 32 * pow(0.01f, 1.f / 2.4f);
    float v = log(1 + h * y) / log(1 + h);
    float curve = v <= 0.7399f ? 1.077f * v :
        v < 0.9909f ? (-1.151f * v + 2.7811f) * v - 0.6302f : 0.5f * (v + 1);
    float mapped = (pow(1 + s, curve) - 1) / s;
    float scale = mapped / (1.1f * y);
    float cr = (gamma.r - y) * scale / 1.4746f;
    float adjusted = mapped - max(0.1f * cr, 0.f);
    return pow(saturate(adjusted + (gamma - y) * scale), 2.4f);
}

static float3 to_srgb(float3 v, uint mapping) {
    float3 linear;
    if (mapping == 4) {
        float3 p3 = select(pow((v + 0.055f) / 1.055f, 2.4f), v / 12.92f, v <= 0.04045f);
        linear = float3(dot(p3, float3(1.224940f, -0.224940f, 0)),
                        dot(p3, float3(-0.042057f, 1.042057f, 0)),
                        dot(p3, float3(-0.019638f, -0.078636f, 1.098274f)));
    } else {
        float3 wide = mapping == 1 ? tone_map(pq(v)) :
                      mapping == 2 ? tone_map(hlg(v)) : pow(v, 2.4f);
        linear = float3(dot(wide, float3(1.660491f, -0.587641f, -0.072850f)),
                        dot(wide, float3(-0.124550f, 1.132900f, -0.008349f)),
                        dot(wide, float3(-0.018151f, -0.100579f, 1.118730f)));
    }
    linear = saturate(linear);
    float3 rgb = select(1.055f * pow(linear, 1.f / 2.4f) - 0.055f,
                        12.92f * linear, linear <= 0.0031308f);
    return floor(255 * rgb + 0.5f);
}

kernel void preview(texture2d<float, access::read> y [[texture(0)]],
                    texture2d<float, access::read> cbcr [[texture(1)]],
                    texture2d<float, access::read> alpha [[texture(2)]],
                    device uchar4 *bgra [[buffer(0)]],
                    constant Program &p [[buffer(1)]],
                    uint2 dest [[thread_position_in_grid]]) {
    if (any(dest >= p.output.xy)) return;
    uint2 size = uint2(y.get_width(), y.get_height());
    uint2 src = ((2 * dest + 1) * size) / (2 * p.output.xy);
    float3 sample = float3(y.read(src).r, cbcr.read(src >> p.input.xy).rg);
    // P010 stores the ten significant bits in the upper part of each word.
    float scale = p.output.z == 8 ? 255.f : (p.output.z == 10 ? 65535.f / 64.f : 65535.f);
    float3 code = round(sample * scale);
    float3 rgb;
    if (p.input.w == Gbr) {
        // Identity carries full-range G in plane 0 and B, R in plane 1.
        float peak = float((1 << p.output.z) - 1);
        rgb = p.output.w == 0 ? code.zxy : to_srgb(code.zxy / peak, p.output.w);
    } else {
        rgb = p.output.w == 0 ? matrix_rgb(int3(code), p) :
              to_srgb(nonlinear_rgb(code, p), p.output.w);
    }
    uchar a = p.input.w == Yuva ? uchar(round(alpha.read(src).r * 255.f)) : 255;
    bgra[dest.y * p.output.x + dest.x] = uchar4(uchar3(clamp(rgb.bgr, 0.f, 255.f)), a);
}
