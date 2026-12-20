// SPDX-License-Identifier: GPL-3.0-or-later
// Inverse Reinhard adapted from hdr-window's RenoDX path, revision c20d568f.
// Copyright (c) 2025 Carlos Lopez Jr. (MIT); assets/licenses/renodx.txt.
// Artistic SDR-to-HDR enhancement, not native HDR reconstruction.
Texture2D<float4> source_texture : register(t0);
SamplerState source_sampler : register(s0);
cbuffer Parameters : register(b0) {
    float2 output_size;
    float2 image_size;
    float2 pan;
    float scale;
    float angle;
    float white_nits;
    float peak_nits;
    float expansion;
    float padding;
};
struct Vertex { float4 position : SV_Position; float2 uv : TEXCOORD0; };
Vertex vs_main(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.position = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
float3 linear_srgb(float3 value) {
    return lerp(value / 12.92, pow((value + 0.055) / 1.055, 2.4), step(0.04045, value));
}
float4 ps_main(Vertex input) : SV_Target {
    float2 relative = (input.uv * output_size - output_size * 0.5 - pan) / scale;
    float sine, cosine;
    sincos(angle, sine, cosine);
    float2 uv = float2(cosine * relative.x + sine * relative.y,
                      -sine * relative.x + cosine * relative.y) / image_size + 0.5;
    float3 canvas = linear_srgb(float3(17, 18, 20) / 255.0) * white_nits / 80.0;
    if (any(uv < 0) || any(uv > 1)) return float4(canvas, 1);
    // WIC photos are premultiplied BGRA; Media Engine produces opaque BGRA.
    float4 sample_value = source_texture.Sample(source_sampler, uv);
    float3 rgb = linear_srgb(saturate(sample_value.rgb / max(sample_value.a, 0.000001)));
    float white_scale = white_nits / 80.0;
    float3 source = rgb * white_scale;
    if (expansion > 0.5) {
        float luma = saturate(dot(rgb, float3(0.2126, 0.7152, 0.0722)));
        float headroom = peak_nits / white_nits;
        const float gray = 0.010;
        float mapped_luma = headroom * (1.0 - gray) * luma
            / (headroom - gray - (headroom - 1.0) * luma);
        source *= luma > 0.000001 ? mapped_luma / luma : 1.0;
        float channel_peak = max(max(source.r, source.g), source.b);
        source *= min(1.0, (peak_nits / 80.0) / max(channel_peak, 0.000001));
    }
    return float4(lerp(canvas, source, sample_value.a), 1);
}
