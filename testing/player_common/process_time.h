/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// What the process has used of the processors, for the line "cpu of the process" of the timing run (-gputime).

#pragma once

#include <windows.h>

#include "player_common/perf_stats.h"

static inline perfstats::ProcessTime ReadProcessTime() {
  // Units of 100 ns; the counts move with the scheduler's clock, which is fine for a task of seconds.
  const auto ms = [](const FILETIME& t) {
    return (double)(((uint64_t)t.dwHighDateTime << 32) | t.dwLowDateTime) / 10000.0;
  };
  perfstats::ProcessTime now = {0.0, 0.0, 0.0};
  FILETIME created, exited, kernel, user;
  if (GetProcessTimes(GetCurrentProcess(), &created, &exited, &kernel, &user)) {
    now.user_ms = ms(user);
    now.kernel_ms = ms(kernel);
  }
  LARGE_INTEGER ticks, frequency;
  QueryPerformanceCounter(&ticks);
  QueryPerformanceFrequency(&frequency);
  now.clock_ms = (double)ticks.QuadPart * 1000.0 / (double)frequency.QuadPart;
  return now;
}
