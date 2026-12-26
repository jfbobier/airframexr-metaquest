#version 450

layout(push_constant) uniform Stream {
    mat4 transform;
    uint eye;
    uint mode;
    float alpha;
    float padding;
    vec4 red;
    vec4 green;
    vec4 blue;
} pc;

layout(set = 0, binding = 0) uniform sampler2D video;
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 out_color;

// Must match the order in stream.rs. Specialization removes unused modes.
layout(constant_id = 0) const float ENABLE_SRGB_CORRECTION = 0.0;
layout(constant_id = 1) const float ENCODING_GAMMA = 0.0;
layout(constant_id = 2) const float ENABLE_UPSCALING = 0.0;
layout(constant_id = 3) const float UPSCALE_USE_EDGE_DIRECTION = 0.0;
layout(constant_id = 4) const float UPSCALE_EDGE_THRESHOLD = 0.0;
layout(constant_id = 5) const float UPSCALE_EDGE_SHARPNESS = 0.0;
layout(constant_id = 6) const float ENABLE_FFE = 0.0;
layout(constant_id = 7) const float EDGE_RATIO_X = 1.0;
layout(constant_id = 8) const float EDGE_RATIO_Y = 1.0;
layout(constant_id = 9) const float LO_BOUND_X = 0.0;
layout(constant_id = 10) const float LO_BOUND_Y = 0.0;
layout(constant_id = 11) const float HI_BOUND_X = 1.0;
layout(constant_id = 12) const float HI_BOUND_Y = 1.0;
layout(constant_id = 13) const float OFFSET_X = 0.0;
layout(constant_id = 14) const float OFFSET_Y = 0.0;
layout(constant_id = 15) const float SCALE_X = 1.0;
layout(constant_id = 16) const float SCALE_Y = 1.0;
layout(constant_id = 17) const float LEFT_CURVE_X = 0.0;
layout(constant_id = 18) const float LEFT_CURVE_Y = 0.0;
layout(constant_id = 19) const float RIGHT_CURVE_X = 0.0;
layout(constant_id = 20) const float RIGHT_CURVE_Y = 0.0;
layout(constant_id = 21) const float EYE_WIDTH = 1.0;
layout(constant_id = 22) const float EYE_HEIGHT = 1.0;

vec2 eyeSize() {
    return vec2(EYE_WIDTH, EYE_HEIGHT);
}

vec3 sampleEye(vec2 p) {
    // Linear 4:2:0 reconstruction can mix chroma from the next eye even
    // at the last luma centre. Keep one extra pixel inside the shared seam.
    vec2 lo = vec2(pc.eye == 0u ? 0.5 : 1.5, 0.5) / eyeSize();
    vec2 hi = vec2(pc.eye == 0u ? 1.5 : 0.5, 0.5) / eyeSize();
    p = clamp(p, lo, 1.0 - hi);
    p.x = (p.x + float(pc.eye)) * 0.5;
    return textureLod(video, p, 0.0).rgb;
}

// YCbCr conversion only allows ordinary samples. Reconstruct the four
// green values in gather order at the actual decoded pixel centres.
vec4 gatherGreen(vec2 p) {
    vec2 q = (floor(p * eyeSize() - 0.5) + 0.5) / eyeSize();
    vec2 stepUV = 1.0 / eyeSize();
    return vec4(sampleEye(q + vec2(0, stepUV.y)).g,
                sampleEye(q + stepUV).g,
                sampleEye(q + vec2(stepUV.x, 0)).g,
                sampleEye(q).g);
}

vec3 rgbToHsv(vec3 rgb) {
    float hi = max(rgb.r, max(rgb.g, rgb.b));
    float delta = hi - min(rgb.r, min(rgb.g, rgb.b));
    if (delta == 0.0) return vec3(0, 0, hi);
    float h = rgb.r == hi ? (rgb.g - rgb.b) / delta :
              rgb.g == hi ? 2.0 + (rgb.b - rgb.r) / delta :
                            4.0 + (rgb.r - rgb.g) / delta;
    return vec3(fract(h / 6.0), delta / hi, hi);
}

// Avoid undefined smoothstep with descending or coincident edges.
float channelMask(float value, vec4 bounds) {
    float lo = bounds.x == bounds.y ? float(value < bounds.x)
        : 1.0 - smoothstep(bounds.x, bounds.y, value);
    float hi = bounds.z == bounds.w ? float(value > bounds.w)
        : smoothstep(bounds.z, bounds.w, value);
    return max(lo, hi);
}

vec3 sgsr(vec2 p, float multiplier);

void main() {
    vec2 p = uv;
    float multiplier = 1.0;
    if (ENABLE_FFE != 0.0) {
        if (pc.eye == 1u) p.x = 1.0 - p.x;
        vec2 lo = vec2(LO_BOUND_X, LO_BOUND_Y);
        vec2 hi = vec2(HI_BOUND_X, HI_BOUND_Y);
        vec2 mid = clamp(p, lo, hi);
        vec2 d = p - mid;
        vec2 curve = mix(vec2(RIGHT_CURVE_X, RIGHT_CURVE_Y),
                         vec2(LEFT_CURVE_X, LEFT_CURVE_Y), lessThan(p, lo));
        vec2 z = 2.0 * d / (1.0 + sqrt(1.0 + curve * abs(d)));
        p = (mid + z - vec2(OFFSET_X, OFFSET_Y)) * vec2(SCALE_X, SCALE_Y);
        if (d.x != 0.0) multiplier *= EDGE_RATIO_X;
        if (d.y != 0.0) multiplier *= EDGE_RATIO_Y;
        if (pc.eye == 1u) p.x = 1.0 - p.x;
    }
    vec3 color = ENABLE_UPSCALING != 0.0 ? sgsr(p, multiplier) : sampleEye(p);
    if (ENABLE_SRGB_CORRECTION != 0.0) {
        color = mix(pow(max((color + 0.055) / 1.055, 0.0), vec3(2.4)),
                    color / 12.92, lessThan(color, vec3(0.04045)));
    }
    if (ENCODING_GAMMA != 0.0) {
        color = mix(pow(max(color, 0.0), vec3(ENCODING_GAMMA)), color,
                    lessThan(color, vec3(0.0)));
    }
    float alpha = pc.alpha;
    if (pc.mode != 0u) {
        vec3 key = clamp(color, 0.0, 1.0);
        if (pc.mode == 2u) {
            key = rgbToHsv(key);
            // Hue bounds can straddle red (0/360 degrees). Use the turn
            // nearest the selected range even with YCbCr rounding.
            key.x += round(0.5 * (pc.red.y + pc.red.z) - key.x);
        }
        alpha = max(channelMask(key.r, pc.red), max(channelMask(key.g, pc.green),
                                                    channelMask(key.b, pc.blue)));
        color = max(color * alpha, 0.0);
    }
    out_color = vec4(color, alpha);
}

//============================================================================================================
//
//
//                  Copyright (c) 2023, Qualcomm Innovation Center, Inc. All rights reserved.
//                              SPDX-License-Identifier: BSD-3-Clause
//
//============================================================================================================

float fastLanczos2(float x)
{
    float wA = x - 4.0;
    float wB = x * wA - wA;
    wA *= wA;
    return wB * wA;
}

vec2 weightY(float dx, float dy, float c, vec3 data) {
    float stdA = data.x;
    vec2 dir = data.yz;
    float edgeDis = ((dx * dir.y) + (dy * dir.x));
    float x = (((dx * dx) + (dy * dy)) + ((edgeDis * edgeDis) * ((clamp(((c * c) * stdA), 0.0, 1.0) * 0.7) + -1.0)));
    float w = fastLanczos2(x);
    return vec2(w, w * c);
}

vec2 weightYned(float dx, float dy, float c, float data) {
    float stdA = data;
    float x = ((dx * dx) + (dy * dy)) * 0.55 + clamp(abs(c) * stdA, 0.0, 1.0);
    float w = fastLanczos2(x);
    return vec2(w, w * c);
}

vec2 edgeDirection(vec4 left, vec4 right)
{
    vec2 dir;
    float RxLz = (right.x + (-left.z));
    float RwLy = (right.w + (-left.y));
    vec2 delta;
    delta.x = (RxLz + RwLy);
    delta.y = (RxLz + (-RwLy));
    float lengthInv = inversesqrt((delta.x * delta.x + 3.075740e-05) + (delta.y * delta.y));
    dir.x = (delta.x * lengthInv);
    dir.y = (delta.y * lengthInv);
    return dir;
}

vec3 sgsr(vec2 p, float multiplier) {
    vec2 dim = eyeSize() * multiplier;
    vec4 viewport_info = vec4(1.0 / dim, dim);
    vec4 color = vec4(sampleEye(p), 0.0);

    vec2 imgCoord = (p * viewport_info.zw) + vec2(-0.5, 0.5);
    vec2 imgCoordPixel = floor(imgCoord);
    vec2 coord = (imgCoordPixel * viewport_info.xy);
    vec2 pl = (imgCoord + (-imgCoordPixel));
    vec4 left = gatherGreen(coord);

    float edgeVote = abs(left.z - left.y) + abs(color[1] - left.y) + abs(color[1] - left.z);
    if (edgeVote > UPSCALE_EDGE_THRESHOLD) {
        coord.x += viewport_info.x;

        vec4 right = gatherGreen(coord + vec2(viewport_info.x, 0.0));
        vec4 upDown;
        vec4 texGatherA = gatherGreen(coord + vec2(0.0, -viewport_info.y));
        upDown.x = texGatherA.w;
        upDown.y = texGatherA.z;
        vec4 texGatherB = gatherGreen(coord + vec2(0.0, viewport_info.y));
        upDown.z = texGatherB.y;
        upDown.w = texGatherB.x;

        float mean = (left.y + left.z + right.x + right.w) * 0.25;
        left = left - vec4(mean);
        right = right - vec4(mean);
        upDown = upDown - vec4(mean);
        color.w = color[1] - mean;

        float sum = (((((abs(left.x) + abs(left.y)) + abs(left.z)) + abs(left.w)) + (((abs(right.x) + abs(right.y)) + abs(right.z)) + abs(right.w))) + (((abs(upDown.x) + abs(upDown.y)) + abs(upDown.z)) + abs(upDown.w)));
        float sumMean = 1.014185e+01 / max(sum, 1e-6);
        float stdA = (sumMean * sumMean);

        vec2 aWY;
        if (UPSCALE_USE_EDGE_DIRECTION != 0.0) {
            vec3 data = vec3(stdA, edgeDirection(left, right));
            aWY = weightY(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightY(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightY(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightY(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightY(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightY(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightY(pl.x, pl.y, left.z, data);
            aWY += weightY(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightY(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightY(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightY(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightY(pl.x - 1.0, pl.y, right.w, data);
        } else {
            float data = stdA;
            aWY = weightYned(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightYned(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightYned(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightYned(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightYned(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightYned(pl.x, pl.y, left.z, data);
            aWY += weightYned(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightYned(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightYned(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightYned(pl.x - 1.0, pl.y, right.w, data);
        }

        float finalY = abs(aWY.x) > 1e-6 ? aWY.y / aWY.x : 0.0;
        float maxY = max(max(left.y, left.z), max(right.x, right.w));
        float minY = min(min(left.y, left.z), min(right.x, right.w));
        float deltaY = clamp(UPSCALE_EDGE_SHARPNESS * finalY, minY, maxY) - color.w;

        //smooth high contrast input
        deltaY = clamp(deltaY, -23.0 / 255.0, 23.0 / 255.0);

        color.x = clamp((color.x + deltaY), 0.0, 1.0);
        color.y = clamp((color.y + deltaY), 0.0, 1.0);
        color.z = clamp((color.z + deltaY), 0.0, 1.0);
    }

    return color.rgb;
}
