#version 300 es
// ============================================================================
// PrismaDesk Android OpenGL ES 3.0 Dual-NV12 4:4:4 Chroma Reconstruction Shader
// Targets: Android phones & tablets (MediaCodec KEY_LOW_LATENCY -> SurfaceTexture / EGL)
// ============================================================================
//
// Full-screen pass: reads normalized [0, 1] luma from the primary Y texture and reconstructs
// the chroma sample either from the single NV12 UV plane or from both Dual-NV12 substreams when
// u_dual_nv12_enabled is 1. Output is RGB in [0, 1] with alpha 1.0; colour matrix and range are
// selected by u_color_space in yuvToRgb().
precision highp float;
precision highp int;

// Interpolated normalized frame coordinate from the vertex stage (0..1 per axis).
in vec2 v_uv;
// Opaque converted output colour in [0, 1].
out vec4 frag_color;

// Frame size in pixels; used to map v_uv to an integer texel index and clamp at the edges.
uniform uvec2 u_resolution;
// Colour space: 0 = BT.709 full-range, 1 = BT.709 video-range, 2 = BT.2020 10-bit HDR.
uniform uint u_color_space;
// Mode flag: 0 = standard single NV12 4:2:0, 1 = Dual-NV12 4:4:4 reconstruction.
uniform uint u_dual_nv12_enabled;

// Primary MediaCodec-decoded NV12 planes (substream 0): u_tex0_y is the full-resolution Y
// plane (fetched with texelFetch), u_tex0_uv is the half-resolution interleaved UV plane
// (sampled with texture() only in single-NV12 mode).
uniform sampler2D u_tex0_y;
uniform sampler2D u_tex0_uv;
// Auxiliary MediaCodec-decoded chroma NV12 planes (substream 1), read only in Dual-NV12 mode:
// u_tex1_y carries the odd_x/even_y and even_x/odd_y chroma pairs in its luma plane, and
// u_tex1_uv carries (U, V) for the odd_x/odd_y pixel of each 2x2 block.
uniform sampler2D u_tex1_y;
uniform sampler2D u_tex1_uv;

// Converts normalized Y, U (Cb) and V (Cr) samples in [0, 1] to RGB clamped to [0, 1].
//   colorSpace 0: BT.709 full-range  (Cb/Cr centred on 0.5, BT.709 matrix)
//   colorSpace 1: BT.709 video-range (luma 16..235 and chroma 16..240 rescaled, BT.709 matrix)
//   colorSpace 2: BT.2020 full-range (Cb/Cr centred on 0.5, BT.2020 matrix)
vec3 yuvToRgb(float y, float u, float v, uint colorSpace) {
    if (colorSpace == 2u) {
        // BT.2020 full-range: 1.47460 / 0.16455 / 0.57135 / 1.88140 are the BT.2020 luma
        // coefficients expressed for the R, G and B rows.
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.47460 * cr;
        float g = y - 0.16455 * cb - 0.57135 * cr;
        float b = y + 1.88140 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    } else if (colorSpace == 1u) {
        // BT.709 video range: expand luma 16..235 and chroma 16..240 to 0..1.
        float yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        float cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
        float r = yn + 1.57480 * cr;
        float g = yn - 0.18733 * cb - 0.46812 * cr;
        float b = yn + 1.85560 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    } else {
        // BT.709 full-range (default).
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.57480 * cr;
        float g = y - 0.18733 * cb - 0.46812 * cr;
        float b = y + 1.85560 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    }
}

// Maps v_uv to a clamped pixel index, reads luma with texelFetch, selects single-NV12 or
// Dual-NV12 chroma reconstruction, and writes opaque RGB.
void main() {
    ivec2 px = ivec2(
        clamp(int(v_uv.x * float(u_resolution.x)), 0, int(u_resolution.x) - 1),
        clamp(int(v_uv.y * float(u_resolution.y)), 0, int(u_resolution.y) - 1)
    );

    float y = texelFetch(u_tex0_y, px, 0).r;
    vec2 uv;

    if (u_dual_nv12_enabled == 0u) {
        // Single NV12: bilinear sample of the half-resolution UV plane at v_uv.
        uv = texture(u_tex0_uv, v_uv).rg;
    } else {
        ivec2 block = px >> 1;
        ivec2 base = block << 1;
        // 2x2 block parity: 0 = even_x/even_y, 1 = odd_x/even_y, 2 = even_x/odd_y, 3 = odd/odd.
        int parity = ((px.y & 1) << 1) | (px.x & 1);

        if (parity == 0) {
            // even_x, even_y: primary UV plane at the shared block coordinate.
            uv = texelFetch(u_tex0_uv, block, 0).rg;
        } else if (parity == 1) {
            // odd_x, even_y: U and V are the left and right texels of the block's top row in
            // the auxiliary luma plane.
            float cb = texelFetch(u_tex1_y, ivec2(base.x, base.y), 0).r;
            float cr = texelFetch(u_tex1_y, ivec2(base.x + 1, base.y), 0).r;
            uv = vec2(cb, cr);
        } else if (parity == 2) {
            // even_x, odd_y: U and V are the left and right texels of the block's bottom row in
            // the auxiliary luma plane.
            float cb = texelFetch(u_tex1_y, ivec2(base.x, base.y + 1), 0).r;
            float cr = texelFetch(u_tex1_y, ivec2(base.x + 1, base.y + 1), 0).r;
            uv = vec2(cb, cr);
        } else {
            // odd_x, odd_y: auxiliary UV plane at the shared block coordinate.
            uv = texelFetch(u_tex1_uv, block, 0).rg;
        }
    }

    vec3 rgb = yuvToRgb(y, uv.x, uv.y, u_color_space);
    frag_color = vec4(rgb, 1.0);
}
