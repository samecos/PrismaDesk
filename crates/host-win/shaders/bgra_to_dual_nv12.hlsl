// PrismaDesk Universal 4:4:4 Fallback Compute Shader: BGRA8 -> Dual-NV12 Chroma Split (BT.709 Full Range)
// Target: cs_5_0 (D3D11)
//
// Each thread processes one 2x2 pixel block and packs all 12 full-resolution YUV 4:4:4 samples
// into two standard 4:2:0 NV12 surfaces so ANY 4:2:0 hardware encoder/decoder (AMD AMF, older Intel QSV,
// mobile SoCs, Apple VideoToolbox 4:2:0) can transport exact full-resolution 4:4:4 chroma:
//
//   Stream 0 NV12 (Valid standalone 4:2:0 preview stream):
//     - Stream0Y  [2x2]: Y(0,0), Y(1,0), Y(0,1), Y(1,1)
//     - Stream0UV [1x1]: (U(0,0), V(0,0))
//
//   Stream 1 NV12 (Auxiliary chroma stream):
//     - Stream1Y  [2x2]:
//         (0,0) = U(1,0),  (1,0) = V(1,0)
//         (0,1) = U(0,1),  (1,1) = V(0,1)
//     - Stream1UV [1x1]: (U(1,1), V(1,1))

// ==== Constant buffer ====
// ConvertParams (register b0): SrcSize is the source texture size in pixels. Each thread owns
// one 2x2 pixel block starting at (dispatchThreadId * 2); Flags and Reserved are unused.
cbuffer ConvertParams : register(b0)
{
    uint2 SrcSize;
    uint Flags;
    uint Reserved;
};

// ==== Resources ====
// Source SRV at t0 plus two NV12 destinations, each exposed as an R8_UNORM luma UAV and an
// R8G8_UNORM chroma UAV. gpu_shader.rs binds them at u0..u3 in stream order: Stream0Y,
// Stream0UV, Stream1Y, Stream1UV.
Texture2D<unorm float4> SrcBgra : register(t0);

// Stream 0 NV12: R8_UNORM luma at u0 and R8G8_UNORM chroma at u1. Stream 0 is a valid 4:2:0
// preview on its own (all Y samples plus the top-left pixel's U/V).
RWTexture2D<unorm float>  Stream0Y  : register(u0);
RWTexture2D<unorm float2> Stream0UV : register(u1);

// Stream 1 NV12: R8_UNORM luma at u2 and R8G8_UNORM chroma at u3. Carries the three remaining
// chroma pairs of every 2x2 block so both streams together reconstruct 4:4:4.
RWTexture2D<unorm float>  Stream1Y  : register(u2);
RWTexture2D<unorm float2> Stream1UV : register(u3);

// ==== BT.709 full-range colour matrix ====
// Same ITU-R BT.709 full-range coefficients as bgra_to_yuv444.hlsl (Kr = 0.2126, Kg = 0.7152,
// Kb = 0.0722). U and V are centred at 0.5 and saturated to [0, 1].
static const float3 BT709_Y = float3( 0.21260000,  0.71520000,  0.07220000);
static const float3 BT709_U = float3(-0.11457211, -0.38542789,  0.50000000);
static const float3 BT709_V = float3( 0.50000000, -0.45415291, -0.04584709);

// ==== Helpers ====
// Converts an RGB triple in [0, 1] (as loaded from the BGRA8 UNORM source) to full-range
// BT.709 (Y, U, V), each channel saturated to [0, 1].
float3 rgb_to_yuv709_full(float3 rgb)
{
    float y = saturate(dot(rgb, BT709_Y));
    float u = saturate(dot(rgb, BT709_U) + 0.5);
    float v = saturate(dot(rgb, BT709_V) + 0.5);
    return float3(y, u, v);
}

// ==== Entry point ====
// One thread per 2x2 pixel block; gpu_shader.rs dispatches ceil(ceil(w/2)/16) x
// ceil(ceil(h/2)/16) groups. Blocks whose top-left pixel is outside SrcSize return early, and
// in-range blocks clamp each of the four sample coordinates to SrcSize - 1 so odd frame
// dimensions replicate the last row and column. Output layout is described in the file header.
[numthreads(16, 16, 1)]
void main(uint3 dispatchThreadId : SV_DispatchThreadID)
{
    uint2 blockCoord = dispatchThreadId.xy;
    uint2 basePx = blockCoord * 2;

    if (basePx.x >= SrcSize.x || basePx.y >= SrcSize.y)
    {
        return;
    }

    uint2 maxPx = SrcSize - uint2(1, 1);
    uint2 p00 = min(basePx + uint2(0, 0), maxPx);
    uint2 p10 = min(basePx + uint2(1, 0), maxPx);
    uint2 p01 = min(basePx + uint2(0, 1), maxPx);
    uint2 p11 = min(basePx + uint2(1, 1), maxPx);

    // D3D samples a B8G8R8A8 texture in logical RGBA order, so .rgb is (R, G, B).
    float3 yuv00 = rgb_to_yuv709_full(SrcBgra.Load(int3(p00, 0)).rgb);
    float3 yuv10 = rgb_to_yuv709_full(SrcBgra.Load(int3(p10, 0)).rgb);
    float3 yuv01 = rgb_to_yuv709_full(SrcBgra.Load(int3(p01, 0)).rgb);
    float3 yuv11 = rgb_to_yuv709_full(SrcBgra.Load(int3(p11, 0)).rgb);

    // Stream 0: Full-resolution luma + top-left even chroma
    Stream0Y[basePx + uint2(0, 0)] = yuv00.x;
    Stream0Y[basePx + uint2(1, 0)] = yuv10.x;
    Stream0Y[basePx + uint2(0, 1)] = yuv01.x;
    Stream0Y[basePx + uint2(1, 1)] = yuv11.x;
    Stream0UV[blockCoord] = float2(yuv00.y, yuv00.z);

    // Stream 1: Remaining 3 chroma pairs packed into 2x2 luma + 1x1 UV
    Stream1Y[basePx + uint2(0, 0)] = yuv10.y; // U(1,0)
    Stream1Y[basePx + uint2(1, 0)] = yuv10.z; // V(1,0)
    Stream1Y[basePx + uint2(0, 1)] = yuv01.y; // U(0,1)
    Stream1Y[basePx + uint2(1, 1)] = yuv01.z; // V(0,1)
    Stream1UV[blockCoord] = float2(yuv11.y, yuv11.z);
}
