// PrismaDesk Zero-Copy GPU Compute Shader: BGRA8 -> Planar YUV 4:4:4 (BT.709 Full Range)
// Target: cs_5_0 (D3D11)
//
// Converts DXGI Desktop Duplication / WGC DXGI_FORMAT_B8G8R8A8_UNORM texture directly in VRAM
// into 3 full-resolution R8_UNORM planes (Y, U, V) with zero CPU readback.
// Matches NVENC Native YUV 4:4:4 (HEVC RExt / Blackwell AV1 High 4:4:4) and Lossless pipelines.

cbuffer ConvertParams : register(b0)
{
    uint2 SrcSize;
    uint Flags;
    uint Reserved;
};

// D3D11 automatically swizzles DXGI_FORMAT_B8G8R8A8_UNORM into .rgb = (R, G, B) in [0.0, 1.0].
Texture2D<unorm float4> SrcBgra : register(t0);

RWTexture2D<unorm float> DstY : register(u0);
RWTexture2D<unorm float> DstU : register(u1);
RWTexture2D<unorm float> DstV : register(u2);

// Exact ITU-R BT.709 full-range matrix coefficients:
// Kr = 0.2126, Kg = 0.7152, Kb = 0.0722
static const float3 BT709_Y = float3( 0.21260000,  0.71520000,  0.07220000);
static const float3 BT709_U = float3(-0.11457211, -0.38542789,  0.50000000);
static const float3 BT709_V = float3( 0.50000000, -0.45415291, -0.04584709);

[numthreads(16, 16, 1)]
void main(uint3 dispatchThreadId : SV_DispatchThreadID)
{
    uint2 coord = dispatchThreadId.xy;
    if (coord.x >= SrcSize.x || coord.y >= SrcSize.y)
    {
        return;
    }

    float3 rgb = SrcBgra.Load(int3(coord, 0)).rgb;

    float y = saturate(dot(rgb, BT709_Y));
    float u = saturate(dot(rgb, BT709_U) + 0.5);
    float v = saturate(dot(rgb, BT709_V) + 0.5);

    DstY[coord] = y;
    DstU[coord] = u;
    DstV[coord] = v;
}
