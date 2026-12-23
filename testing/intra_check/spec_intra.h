/*
 * Intra prediction as the text of the AV1 specification (v1.0.0 with Errata 1) has it: the expected samples of
 * the intra check. 7.11.2 with all of its processes, chroma from luma (7.11.5), the blend of an inter-intra block
 * (7.11.3.14) and the residual (7.12.3), one transform block after the other. Names, order and tables are those of
 * the text, so that the two can be read side by side; nothing here is meant to be fast. 4:2:0.
 */
#ifndef INTRA_CHECK_SPEC_INTRA_H_
#define INTRA_CHECK_SPEC_INTRA_H_

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>

namespace spec {

enum { DC_PRED, V_PRED, H_PRED, D45_PRED, D135_PRED, D113_PRED, D157_PRED, D203_PRED, D67_PRED,
       SMOOTH_PRED, SMOOTH_V_PRED, SMOOTH_H_PRED, PAETH_PRED, UV_CFL_PRED };
enum { ANGLE_STEP = 3, INTRA_EDGE_TAPS = 5, INTRA_FILTER_SCALE_BITS = 4, MI_SIZE = 4 };

// 9.3
static const int Mode_To_Angle[13] = { 0, 90, 180, 45, 135, 113, 157, 203, 67, 0, 0, 0, 0 };
static const int Dr_Intra_Derivative[90] = {
  0, 0, 0, 1023, 0, 0, 547, 0, 0, 372, 0, 0, 0, 0,
  273, 0, 0, 215, 0, 0, 178, 0, 0, 151, 0, 0, 132, 0, 0,
  116, 0, 0, 102, 0, 0, 0, 90, 0, 0, 80, 0, 0, 71, 0, 0,
  64, 0, 0, 57, 0, 0, 51, 0, 0, 45, 0, 0, 0, 40, 0, 0,
  35, 0, 0, 31, 0, 0, 27, 0, 0, 23, 0, 0, 19, 0, 0,
  15, 0, 0, 0, 0, 11, 0, 0, 7, 0, 0, 3, 0, 0
};
static const int Sm_Weights_Tx_4x4[4] = { 255, 149, 85, 64 };
static const int Sm_Weights_Tx_8x8[8] = { 255, 197, 146, 105, 73, 50, 37, 32 };
static const int Sm_Weights_Tx_16x16[16] = { 255, 225, 196, 170, 145, 123, 102, 84, 68, 54, 43, 33, 26, 20, 17, 16 };
static const int Sm_Weights_Tx_32x32[32] = { 255, 240, 225, 210, 196, 182, 169, 157, 145, 133, 122, 111, 101, 92, 83, 74,
                                             66,  59,  52,  45,  39,  34,  29,  25,  21,  17,  14,  12,  10,  9,  8,  8 };
static const int Sm_Weights_Tx_64x64[64] = { 255, 248, 240, 233, 225, 218, 210, 203, 196, 189, 182, 176, 169, 163, 156,
                                             150, 144, 138, 133, 127, 121, 116, 111, 106, 101, 96, 91, 86, 82, 77, 73, 69,
                                             65, 61, 57, 54, 50, 47, 44, 41, 38, 35, 32, 29, 27, 25, 22, 20, 18, 16, 15,
                                             13, 12, 10, 9, 8, 7, 6, 6, 5, 5, 4, 4, 4 };
static const int *const Sm_Weights[7] = { nullptr, nullptr, Sm_Weights_Tx_4x4, Sm_Weights_Tx_8x8, Sm_Weights_Tx_16x16,
                                          Sm_Weights_Tx_32x32, Sm_Weights_Tx_64x64 };  // by log2W or log2H
static const int Intra_Filter_Taps[5][8][7] = {
  { { -6, 10, 0, 0, 0, 12, 0 },
    { -5, 2, 10, 0, 0, 9, 0 },
    { -3, 1, 1, 10, 0, 7, 0 },
    { -3, 1, 1, 2, 10, 5, 0 },
    { -4, 6, 0, 0, 0, 2, 12 },
    { -3, 2, 6, 0, 0, 2, 9 },
    { -3, 2, 2, 6, 0, 2, 7 },
    { -3, 1, 2, 2, 6, 3, 5 } },
  { { -10, 16, 0, 0, 0, 10, 0 },
    { -6, 0, 16, 0, 0, 6, 0 },
    { -4, 0, 0, 16, 0, 4, 0 },
    { -2, 0, 0, 0, 16, 2, 0 },
    { -10, 16, 0, 0, 0, 0, 10 },
    { -6, 0, 16, 0, 0, 0, 6 },
    { -4, 0, 0, 16, 0, 0, 4 },
    { -2, 0, 0, 0, 16, 0, 2 } },
  { { -8, 8, 0, 0, 0, 16, 0 },
    { -8, 0, 8, 0, 0, 16, 0 },
    { -8, 0, 0, 8, 0, 16, 0 },
    { -8, 0, 0, 0, 8, 16, 0 },
    { -4, 4, 0, 0, 0, 0, 16 },
    { -4, 0, 4, 0, 0, 0, 16 },
    { -4, 0, 0, 4, 0, 0, 16 },
    { -4, 0, 0, 0, 4, 0, 16 } },
  { { -2, 8, 0, 0, 0, 10, 0 },
    { -1, 3, 8, 0, 0, 6, 0 },
    { -1, 2, 3, 8, 0, 4, 0 },
    { 0, 1, 2, 3, 8, 2, 0 },
    { -1, 4, 0, 0, 0, 3, 10 },
    { -1, 3, 4, 0, 0, 4, 6 },
    { -1, 2, 3, 4, 0, 4, 4 },
    { -1, 2, 2, 3, 4, 3, 3 } },
  { { -12, 14, 0, 0, 0, 14, 0 },
    { -10, 0, 14, 0, 0, 12, 0 },
    { -9, 0, 0, 14, 0, 11, 0 },
    { -8, 0, 0, 0, 14, 10, 0 },
    { -10, 12, 0, 0, 0, 0, 14 },
    { -9, 1, 12, 0, 0, 0, 12 },
    { -8, 0, 0, 12, 0, 1, 11 },
    { -7, 0, 0, 1, 12, 1, 9 } }
};
static const int Intra_Edge_Kernel[3][INTRA_EDGE_TAPS] = { { 0, 4, 8, 4, 0 }, { 0, 5, 6, 5, 0 }, { 2, 4, 4, 4, 2 } };

// The frame, as far as the processes know of it. CurrFrame[plane][y][x] is get() and set().
struct Frame {
  int BitDepth;
  int MiCols, MiRows;
  int enable_intra_edge_filter;
  uint8_t *samples;  // 8 bits: a byte a sample, more: two
  int offset[3], stride[3];

  uint8_t *at(int plane, int y, int x) const {
    return samples + offset[plane] + y * stride[plane] + x * (BitDepth > 8 ? 2 : 1);
  }
  int get(int plane, int y, int x) const {
    const uint8_t *sample = at(plane, y, x);
    return BitDepth > 8 ? sample[0] | sample[1] << 8 : sample[0];
  }
  void set(int plane, int y, int x, int value) const {
    uint8_t *sample = at(plane, y, x);
    sample[0] = (uint8_t)value;
    if (BitDepth > 8) sample[1] = (uint8_t)(value >> 8);
  }
  int Clip1(int value) const { return std::min(std::max(value, 0), (1 << BitDepth) - 1); }
};

// A transform block: what predict_intra() is called with (5.11.35), and the syntax elements it looks at.
struct Block {
  int plane, x, y, log2W, log2H;
  int haveLeft, haveAbove, haveAboveRight, haveBelowLeft;
  int mode;
  int angleDelta;                           // AngleDeltaY or AngleDeltaUV
  int filterType;                           // what 7.11.2.8 gives
  int use_filter_intra, filter_intra_mode;
  int alpha, MaxLumaW, MaxLumaH;            // UV_CFL_PRED: CflAlphaU or CflAlphaV
  const uint8_t *Mask;                      // an inter-intra block: its weights, w in a row; else null
  const uint8_t *Residual;                  // 16 bits each; null: it has none
  int residual_stride;                      // in bytes
};

inline int Round2(int x, int n) { return n ? (x + (1 << (n - 1))) >> n : x; }
inline int Round2Signed(int x, int n) { return x >= 0 ? Round2(x, n) : -Round2(-x, n); }

// AboveRow and LeftCol: from -1 on, from -2 on when they are upsampled.
struct Edge {
  int samples[2 + 256];
  int &operator[](int i) {
    if (i < -2 || i >= 256) {
      fprintf(stderr, "spec_intra: sample %d of an edge\n", i);
      abort();
    }
    return samples[i + 2];
  }
};

class IntraPrediction {
 public:
  IntraPrediction(const Frame &frame, const Block &block)
      : f_(frame), b_(block), w_(1 << block.log2W), h_(1 << block.log2H) {}

  // 7.11.2.1, and what follows it for a block of the kind.
  void run() {
    const int plane = b_.plane, x = b_.x, y = b_.y, w = w_, h = h_;
    const int subsampling = plane > 0;
    maxX_ = ((f_.MiCols * MI_SIZE) >> subsampling) - 1;
    maxY_ = ((f_.MiRows * MI_SIZE) >> subsampling) - 1;
    const int mid = 1 << (f_.BitDepth - 1);
    for (int i = 0; i < w + h; ++i) {
      if (!b_.haveAbove && b_.haveLeft) {
        AboveRow[i] = f_.get(plane, y, x - 1);
      } else if (!b_.haveAbove) {
        AboveRow[i] = mid - 1;
      } else {
        const int aboveLimit = std::min(maxX_, x + (b_.haveAboveRight ? 2 * w : w) - 1);
        AboveRow[i] = f_.get(plane, y - 1, std::min(aboveLimit, x + i));
      }
      if (!b_.haveLeft && b_.haveAbove) {
        LeftCol[i] = f_.get(plane, y - 1, x);
      } else if (!b_.haveLeft) {
        LeftCol[i] = mid + 1;
      } else {
        const int leftLimit = std::min(maxY_, y + (b_.haveBelowLeft ? 2 * h : h) - 1);
        LeftCol[i] = f_.get(plane, std::min(leftLimit, y + i), x - 1);
      }
    }
    AboveRow[-1] = b_.haveAbove && b_.haveLeft ? f_.get(plane, y - 1, x - 1)
                   : b_.haveAbove              ? f_.get(plane, y - 1, x)
                   : b_.haveLeft               ? f_.get(plane, y, x - 1)
                                               : mid;
    LeftCol[-1] = AboveRow[-1];

    const int mode = b_.mode == UV_CFL_PRED ? (int)DC_PRED : b_.mode;
    if (plane == 0 && b_.use_filter_intra) {
      recursive();
    } else if (mode >= V_PRED && mode <= D67_PRED) {
      directional(mode);
    } else if (mode == SMOOTH_PRED || mode == SMOOTH_V_PRED || mode == SMOOTH_H_PRED) {
      smooth(mode);
    } else if (mode == DC_PRED) {
      dc();
    } else {
      basic();
    }
    for (int i = 0; i < h; ++i) {
      for (int j = 0; j < w; ++j) {
        // 7.11.3.14: the inter prediction of an inter-intra block is what the frame has there.
        const int m = b_.Mask ? b_.Mask[i * w + j] : 64;
        f_.set(plane, y + i, x + j, Round2(m * pred[i][j] + (64 - m) * f_.get(plane, y + i, x + j), 6));
      }
    }
    if (b_.mode == UV_CFL_PRED) chroma_from_luma();
    if (b_.Residual) reconstruct();
  }

 private:
  const Frame &f_;
  const Block &b_;
  const int w_, h_;
  int maxX_ = 0, maxY_ = 0;
  Edge AboveRow, LeftCol;
  int pred[64][64];

  // 7.11.2.2
  void basic() {
    for (int i = 0; i < h_; ++i) {
      for (int j = 0; j < w_; ++j) {
        const int base = AboveRow[j] + LeftCol[i] - AboveRow[-1];
        const int pLeft = abs(base - LeftCol[i]);
        const int pTop = abs(base - AboveRow[j]);
        const int pTopLeft = abs(base - AboveRow[-1]);
        if (pLeft <= pTop && pLeft <= pTopLeft) {
          pred[i][j] = LeftCol[i];
        } else if (pTop <= pTopLeft) {
          pred[i][j] = AboveRow[j];
        } else {
          pred[i][j] = AboveRow[-1];
        }
      }
    }
  }

  // 7.11.2.3
  void recursive() {
    const int w4 = w_ >> 2;
    const int h2 = h_ >> 1;
    for (int i2 = 0; i2 < h2; ++i2) {
      for (int j4 = 0; j4 < w4; ++j4) {
        int p[7];
        for (int i = 0; i < 7; ++i) {
          if (i < 5) {
            if (i2 == 0) {
              p[i] = AboveRow[(j4 << 2) + i - 1];
            } else if (j4 == 0 && i == 0) {
              p[i] = LeftCol[(i2 << 1) - 1];
            } else {
              p[i] = pred[(i2 << 1) - 1][(j4 << 2) + i - 1];
            }
          } else if (j4 == 0) {
            p[i] = LeftCol[(i2 << 1) + i - 5];
          } else {
            p[i] = pred[(i2 << 1) + i - 5][(j4 << 2) - 1];
          }
        }
        for (int i1 = 0; i1 < 2; ++i1) {
          for (int j1 = 0; j1 < 4; ++j1) {
            int pr = 0;
            for (int i = 0; i < 7; ++i) pr += Intra_Filter_Taps[b_.filter_intra_mode][(i1 << 2) + j1][i] * p[i];
            pred[(i2 << 1) + i1][(j4 << 2) + j1] = f_.Clip1(Round2Signed(pr, INTRA_FILTER_SCALE_BITS));
          }
        }
      }
    }
  }

  // 7.11.2.4
  void directional(int mode) {
    const int w = w_, h = h_;
    const int pAngle = Mode_To_Angle[mode] + b_.angleDelta * ANGLE_STEP;
    int upsampleAbove = 0;
    int upsampleLeft = 0;
    if (f_.enable_intra_edge_filter) {
      const int filterType = b_.filterType;
      if (pAngle != 90 && pAngle != 180) {
        if (pAngle > 90 && pAngle < 180 && w + h >= 24) {
          // 7.11.2.7
          const int s = LeftCol[0] * 5 + AboveRow[-1] * 6 + AboveRow[0] * 5;
          LeftCol[-1] = AboveRow[-1] = Round2(s, 4);
        }
        if (b_.haveAbove) {
          const int strength = edge_filter_strength(w, h, filterType, pAngle - 90);
          const int numPx = std::min(w, maxX_ - b_.x + 1) + (pAngle < 90 ? h : 0) + 1;
          filter_edge(numPx, strength, &AboveRow);
        }
        if (b_.haveLeft) {
          const int strength = edge_filter_strength(w, h, filterType, pAngle - 180);
          const int numPx = std::min(h, maxY_ - b_.y + 1) + (pAngle > 180 ? w : 0) + 1;
          filter_edge(numPx, strength, &LeftCol);
        }
      }
      upsampleAbove = use_upsample(w, h, filterType, pAngle - 90);
      if (upsampleAbove) upsample_edge(w + (pAngle < 90 ? h : 0), &AboveRow);
      upsampleLeft = use_upsample(w, h, filterType, pAngle - 180);
      if (upsampleLeft) upsample_edge(h + (pAngle > 180 ? w : 0), &LeftCol);
    }
    const int dx = pAngle < 90                    ? Dr_Intra_Derivative[pAngle]
                   : pAngle > 90 && pAngle < 180 ? Dr_Intra_Derivative[180 - pAngle]
                                                  : 0;
    const int dy = pAngle > 90 && pAngle < 180 ? Dr_Intra_Derivative[pAngle - 90]
                   : pAngle > 180               ? Dr_Intra_Derivative[270 - pAngle]
                                                : 0;
    for (int i = 0; i < h; ++i) {
      for (int j = 0; j < w; ++j) {
        if (pAngle < 90) {
          const int idx = (i + 1) * dx;
          const int base = (idx >> (6 - upsampleAbove)) + (j << upsampleAbove);
          const int shift = ((idx << upsampleAbove) >> 1) & 0x1F;
          const int maxBaseX = (w + h - 1) << upsampleAbove;
          pred[i][j] = base < maxBaseX ? between(AboveRow, base, shift) : AboveRow[maxBaseX];
        } else if (pAngle > 90 && pAngle < 180) {
          int idx = j * 64 - (i + 1) * dx;
          int base = idx >> (6 - upsampleAbove);
          if (base >= -(1 << upsampleAbove)) {
            const int shift = ((idx * (1 << upsampleAbove)) >> 1) & 0x1F;
            pred[i][j] = between(AboveRow, base, shift);
          } else {
            idx = i * 64 - (j + 1) * dy;
            base = idx >> (6 - upsampleLeft);
            const int shift = ((idx * (1 << upsampleLeft)) >> 1) & 0x1F;
            pred[i][j] = between(LeftCol, base, shift);
          }
        } else if (pAngle > 180) {
          const int idx = (j + 1) * dy;
          const int base = (idx >> (6 - upsampleLeft)) + (i << upsampleLeft);
          const int shift = ((idx << upsampleLeft) >> 1) & 0x1F;
          pred[i][j] = between(LeftCol, base, shift);
        } else if (pAngle == 90) {
          pred[i][j] = AboveRow[j];
        } else {
          pred[i][j] = LeftCol[i];
        }
      }
    }
  }
  static int between(Edge &edge, int base, int shift) {
    return Round2(edge[base] * (32 - shift) + edge[base + 1] * shift, 5);
  }

  // 7.11.2.5
  void dc() {
    int sum = 0;
    int avg = 1 << (f_.BitDepth - 1);
    if (b_.haveLeft && b_.haveAbove) {
      for (int k = 0; k < h_; k++) sum += LeftCol[k];
      for (int k = 0; k < w_; k++) sum += AboveRow[k];
      sum += (w_ + h_) >> 1;
      avg = sum / (w_ + h_);
    } else if (b_.haveLeft) {
      for (int k = 0; k < h_; k++) sum += LeftCol[k];
      avg = f_.Clip1((sum + (h_ >> 1)) >> b_.log2H);
    } else if (b_.haveAbove) {
      for (int k = 0; k < w_; k++) sum += AboveRow[k];
      avg = f_.Clip1((sum + (w_ >> 1)) >> b_.log2W);
    }
    for (int i = 0; i < h_; ++i) {
      for (int j = 0; j < w_; ++j) pred[i][j] = avg;
    }
  }

  // 7.11.2.6
  void smooth(int mode) {
    const int *smWeightsX = Sm_Weights[b_.log2W];
    const int *smWeightsY = Sm_Weights[b_.log2H];
    for (int i = 0; i < h_; ++i) {
      for (int j = 0; j < w_; ++j) {
        const int smoothV = smWeightsY[i] * AboveRow[j] + (256 - smWeightsY[i]) * LeftCol[h_ - 1];
        const int smoothH = smWeightsX[j] * LeftCol[i] + (256 - smWeightsX[j]) * AboveRow[w_ - 1];
        pred[i][j] = mode == SMOOTH_PRED     ? Round2(smoothV + smoothH, 9)
                     : mode == SMOOTH_V_PRED ? Round2(smoothV, 8)
                                             : Round2(smoothH, 8);
      }
    }
  }

  // 7.11.2.9
  static int edge_filter_strength(int w, int h, int filterType, int delta) {
    const int d = abs(delta);
    const int blkWh = w + h;
    int strength = 0;
    if (filterType == 0) {
      if (blkWh <= 8) {
        if (d >= 56) strength = 1;
      } else if (blkWh <= 12) {
        if (d >= 40) strength = 1;
      } else if (blkWh <= 16) {
        if (d >= 40) strength = 1;
      } else if (blkWh <= 24) {
        if (d >= 8) strength = 1;
        if (d >= 16) strength = 2;
        if (d >= 32) strength = 3;
      } else if (blkWh <= 32) {
        strength = 1;
        if (d >= 4) strength = 2;
        if (d >= 32) strength = 3;
      } else {
        strength = 3;
      }
    } else {
      if (blkWh <= 8) {
        if (d >= 40) strength = 1;
        if (d >= 64) strength = 2;
      } else if (blkWh <= 16) {
        if (d >= 20) strength = 1;
        if (d >= 48) strength = 2;
      } else if (blkWh <= 24) {
        if (d >= 4) strength = 3;
      } else {
        strength = 3;
      }
    }
    return strength;
  }

  // 7.11.2.10
  static int use_upsample(int w, int h, int filterType, int delta) {
    const int d = abs(delta);
    const int blkWh = w + h;
    if (d <= 0 || d >= 40) return 0;
    return filterType == 0 ? blkWh <= 16 : blkWh <= 8;
  }

  // 7.11.2.11
  void upsample_edge(int numPx, Edge *edge) {
    Edge &buf = *edge;
    int dup[64];
    dup[0] = buf[-1];
    for (int i = -1; i < numPx; i++) dup[i + 2] = buf[i];
    dup[numPx + 2] = buf[numPx - 1];
    buf[-2] = dup[0];
    for (int i = 0; i < numPx; i++) {
      const int s = -dup[i] + (9 * dup[i + 1]) + (9 * dup[i + 2]) - dup[i + 3];
      buf[2 * i - 1] = f_.Clip1(Round2(s, 4));
      buf[2 * i] = dup[i + 2];
    }
  }

  // 7.11.2.12
  static void filter_edge(int sz, int strength, Edge *samples) {
    if (strength == 0) return;
    int edge[129];
    for (int i = 0; i < sz; ++i) edge[i] = (*samples)[i - 1];
    for (int i = 1; i < sz; ++i) {
      int s = 0;
      for (int j = 0; j < INTRA_EDGE_TAPS; ++j) {
        const int k = std::min(std::max(i - 2 + j, 0), sz - 1);
        s += Intra_Edge_Kernel[strength - 1][j] * edge[k];
      }
      (*samples)[i - 1] = (s + 8) >> 4;
    }
  }

  // 7.11.5
  void chroma_from_luma() {
    enum { subX = 1, subY = 1 };
    static int L[32][32];
    int lumaAvg = 0;
    for (int i = 0; i < h_; i++) {
      const int lumaY = std::min((b_.y + i) << subY, b_.MaxLumaH - (1 << subY));
      for (int j = 0; j < w_; j++) {
        const int lumaX = std::min((b_.x + j) << subX, b_.MaxLumaW - (1 << subX));
        int t = 0;
        for (int dy = 0; dy <= subY; dy += 1) {
          for (int dx = 0; dx <= subX; dx += 1) t += f_.get(0, lumaY + dy, lumaX + dx);
        }
        const int v = t << (3 - subX - subY);
        L[i][j] = v;
        lumaAvg += v;
      }
    }
    lumaAvg = Round2(lumaAvg, b_.log2W + b_.log2H);
    for (int i = 0; i < h_; i++) {
      for (int j = 0; j < w_; j++) {
        const int dc = f_.get(b_.plane, b_.y + i, b_.x + j);
        const int scaledLuma = Round2Signed(b_.alpha * (L[i][j] - lumaAvg), 6);
        f_.set(b_.plane, b_.y + i, b_.x + j, f_.Clip1(dc + scaledLuma));
      }
    }
  }

  // 7.12.3, step 3 (flipped blocks are the business of the transforms)
  void reconstruct() {
    for (int i = 0; i < h_; ++i) {
      for (int j = 0; j < w_; ++j) {
        int16_t residual;
        memcpy(&residual, b_.Residual + i * b_.residual_stride + 2 * j, 2);
        f_.set(b_.plane, b_.y + i, b_.x + j, f_.Clip1(f_.get(b_.plane, b_.y + i, b_.x + j) + residual));
      }
    }
  }
};

}  // namespace spec

#endif  // INTRA_CHECK_SPEC_INTRA_H_
