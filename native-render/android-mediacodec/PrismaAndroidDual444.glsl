#version 300 es
// ============================================================================
// PrismaDesk Android OpenGL ES 3.0 Dual-NV12 4:4:4 Chroma Reconstruction Shader
// Targets: Android phones & tablets (MediaCodec KEY_LOW_LATENCY -> SurfaceTexture / EGL)
// ============================================================================
precision highp float;
precision highp int;

in vec2 v_uv;
out vec4 frag_color;

uniform uvec2 u_resolution;
// 0 = BT.709 Full-Range, 1 = BT.709 Video-Range, 2 = BT.2020 10-bit HDR
uniform uint u_color_space;
// 0 = Standard Single NV12 4:2:0, 1 = Dual-NV12 4:4:4 Reconstruction
uniform uint u_dual_nv12_enabled;

// Primary MediaCodec decoded NV12 planes (Y: R8, UV: RG8)
uniform sampler2D u_tex0_y;
uniform sampler2D u_tex0_uv;
// Auxiliary MediaCodec decoded chroma NV12 planes (Y: R8 packed odd UV, UV: RG8 odd-odd UV)
uniform sampler2D u_tex1_y;
uniform sampler2D u_tex1_uv;

vec3 yuvToRgb(float y, float u, float v, uint colorSpace) {
    if (colorSpace == 2u) {
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.47460 * cr;
        float g = y - 0.16455 * cb - 0.57135 * cr;
        float b = y + 1.88140 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    } else if (colorSpace == 1u) {
        float yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        float cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
        float r = yn + 1.57480 * cr;
        float g = yn - 0.18733 * cb - 0.46812 * cr;
        float b = yn + 1.85560 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    } else {
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.57480 * cr;
        float g = y - 0.18733 * cb - 0.46812 * cr;
        float b = y + 1.85560 * cb;
        return clamp(vec3(r, g, b), 0.0, 1.0);
    }
}

void main() {
    ivec2 px = ivec2(
        clamp(int(v_uv.x * float(u_resolution.x)), 0, int(u_resolution.x) - 1),
        clamp(int(v_uv.y * float(u_resolution.y)), 0, int(u_resolution.y) - 1)
    );

    float y = texelFetch(u_tex0_y, px, 0).r;
    vec2 uv;

    if (u_dual_nv12_enabled == 0u) {
        uv = texture(u_tex0_uv, v_uv).rg;
    } else {
        ivec2 block = px >> 1;
        ivec2 base = block << 1;
        int parity = ((px.y & 1) << 1) | (px.x & 1);

        if (parity == 0) {
            uv = texelFetch(u_tex0_uv, block, 0).rg;
        } else if (parity == 1) {
            float cb = texelFetch(u_tex1_y, ivec2(base.x, base.y), 0).r;
            float cr = texelFetch(u_tex1_y, ivec2(base.x + 1, base.y), 0).r;
            uv = vec2(cb, cr);
        } else if (parity == 2) {
            float cb = texelFetch(u_tex1_y, ivec2(base.x, base.y + 1), 0).r;
            float cr = texelFetch(u_tex1_y, ivec2(base.x + 1, base.y + 1), 0).r;
            uv = vec2(cb, cr);
        } else {
            uv = texelFetch(u_tex1_uv, block, 0).rg;
        }
    }

    vec3 rgb = yuvToRgb(y, uv.x, uv.y, u_color_space);
    frag_color = vec4(rgb, 1.0);
}
