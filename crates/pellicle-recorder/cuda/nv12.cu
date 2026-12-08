// BGRA (8-bit, any texture source) -> NV12, BT.709 limited range: the same
// coefficients and rounding as convert.rs's GLES shaders, so NVENC and VA-API
// recordings have the same colour. One thread per 2x2 block: four Y samples
// and their averaged Cb/Cr. Odd edges repeat the last column/row (clamp).
//
// Regenerate nv12.ptx with ../../../scripts/gen-nv12-ptx.sh (needs nvcc);
// builds use the checked-in PTX and never need the CUDA toolkit.

extern "C" __global__ void bgra_to_nv12(cudaTextureObject_t src, int w, int h,
                                         unsigned char *y, unsigned long long y_pitch,
                                         unsigned char *uv, unsigned long long uv_pitch)
{
    int bx = blockIdx.x * blockDim.x + threadIdx.x;
    int by = blockIdx.y * blockDim.y + threadIdx.y;
    int x = bx * 2, yy = by * 2;
    if (x >= w || yy >= h) return;
    float r = 0.f, g = 0.f, b = 0.f;
#pragma unroll
    for (int j = 0; j < 2; j++) {
#pragma unroll
        for (int i = 0; i < 2; i++) {
            int sx = min(x + i, w - 1), sy = min(yy + j, h - 1);
            uchar4 p = tex2D<uchar4>(src, sx, sy);
            float pr = p.z, pg = p.y, pb = p.x;
            if (x + i < w && yy + j < h) {
                float v = 0.18259f * pr + 0.61423f * pg + 0.06201f * pb + 16.0f;
                y[(unsigned long long)(yy + j) * y_pitch + x + i] = (unsigned char)__float2int_rn(v);
            }
            r += pr; g += pg; b += pb;
        }
    }
    r *= 0.25f; g *= 0.25f; b *= 0.25f;
    float cb = -0.10064f * r - 0.33857f * g + 0.43922f * b + 128.0f;
    float cr = 0.43922f * r - 0.39894f * g - 0.04027f * b + 128.0f;
    unsigned char *o = uv + (unsigned long long)by * uv_pitch + x;
    o[0] = (unsigned char)__float2int_rn(fminf(fmaxf(cb, 0.f), 255.f));
    o[1] = (unsigned char)__float2int_rn(fminf(fmaxf(cr, 0.f), 255.f));
}
