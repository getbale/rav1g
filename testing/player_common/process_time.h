/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// What the process and each of its threads have used of the processors, for the lines "cpu of the process" and
// "cpu of the thread" of the timing run (-gputime).

#pragma once

#include <windows.h>
#include <intrin.h>

#include <string>
#include <vector>

#include "player_common/perf_stats.h"

// A function of the system library that `known` is a function of, or null. The headers hide some from an app, and the
// player may import from a few libraries only (testing/uwp_imports).
template <typename Function>
static inline Function SystemFunction(const void* known, const char* name) {
  void* library = nullptr;
  RtlPcToFileHeader((void*)known, &library);
  return library ? (Function)GetProcAddress((HMODULE)library, name) : nullptr;
}

template <typename Function>
static inline Function KernelFunction(const char* name) {
  return SystemFunction<Function>((const void*)&GetCurrentProcessId, name);
}

template <typename Function>
static inline Function NtFunction(const char* name) {
  return SystemFunction<Function>((const void*)&RtlPcToFileHeader, name);
}

// Names the calling thread for debuggers, profilers and the lines of the timing run.
static inline void NameThread(const wchar_t* name) {
  static const auto set = KernelFunction<HRESULT(WINAPI*)(HANDLE, PCWSTR)>("SetThreadDescription");
  if (set) set(GetCurrentThread(), name);
}

// The name of the module that holds `address`, from the export directory of its image in memory.
static inline std::string ModuleOf(void* address) {
  void* base = nullptr;
  if (!address || !RtlPcToFileHeader(address, &base) || !base) return "?";
  const char* image = (const char*)base;
  const IMAGE_NT_HEADERS* headers = (const IMAGE_NT_HEADERS*)(image + ((const IMAGE_DOS_HEADER*)image)->e_lfanew);
  const IMAGE_DATA_DIRECTORY& exports = headers->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT];
  if (!exports.Size) return "the program";
  return image + ((const IMAGE_EXPORT_DIRECTORY*)(image + exports.VirtualAddress))->Name;
}

// The description of a thread (NameThread; Rust gives its threads' names there), or in brackets the module its code
// starts in.
static inline std::string ThreadName(HANDLE thread) {
  static const auto describe = KernelFunction<HRESULT(WINAPI*)(HANDLE, PWSTR*)>("GetThreadDescription");
  static const auto release = KernelFunction<HLOCAL(WINAPI*)(HLOCAL)>("LocalFree");
  static const auto query = NtFunction<LONG(NTAPI*)(HANDLE, int, PVOID, ULONG, PULONG)>("NtQueryInformationThread");
  PWSTR wide = nullptr;
  std::string name;
  if (describe && SUCCEEDED(describe(thread, &wide)) && wide) {
    for (const wchar_t* c = wide; *c; ++c) name.push_back(*c < 128 ? (char)*c : '?');
    if (release) release(wide);
  }
  if (!name.empty()) return name;
  void* start = nullptr;
  const int start_address = 9;  // ThreadQuerySetWin32StartAddress
  if (!query || query(thread, start_address, &start, sizeof(start), nullptr) < 0) start = nullptr;
  return "(" + ModuleOf(start) + ")";
}

static inline double FileTimeMs(const FILETIME& t) {
  return (double)(((uint64_t)t.dwHighDateTime << 32) | t.dwLowDateTime) / 10000.0;
}

static inline perfstats::ProcessTime ReadProcessTime() {
  using Cycles = BOOL(WINAPI*)(HANDLE, PULONG64);
  static const auto process_cycles = KernelFunction<Cycles>("QueryProcessCycleTime");
  static const auto thread_cycles = KernelFunction<Cycles>("QueryThreadCycleTime");
  static const auto thread_id = KernelFunction<DWORD(WINAPI*)(HANDLE)>("GetThreadId");
  static const auto next_thread =
      NtFunction<LONG(NTAPI*)(HANDLE, HANDLE, ACCESS_MASK, ULONG, ULONG, PHANDLE)>("NtGetNextThread");

  perfstats::ProcessTime now;
  FILETIME created, exited, kernel, user;
  // These two are counted at the clock's interrupts, 64 a second: a thread that starts its work at a timer's interrupt
  // is counted too often or too rarely. The cycles are exact.
  if (GetProcessTimes(GetCurrentProcess(), &created, &exited, &kernel, &user)) {
    now.user_ms = FileTimeMs(user);
    now.kernel_ms = FileTimeMs(kernel);
  }
  ULONG64 cycles = 0;
  if (process_cycles && process_cycles(GetCurrentProcess(), &cycles)) now.cycles = cycles;
  LARGE_INTEGER ticks, frequency;
  QueryPerformanceCounter(&ticks);
  QueryPerformanceFrequency(&frequency);
  now.clock_ms = (double)ticks.QuadPart * 1000.0 / (double)frequency.QuadPart;
  now.clock_cycles = __rdtsc();

  if (!next_thread || !thread_cycles || !thread_id) return now;
  HANDLE thread = nullptr;
  for (;;) {
    HANDLE next = nullptr;
    const LONG status = next_thread(GetCurrentProcess(), thread, THREAD_QUERY_INFORMATION, 0, 0, &next);
    if (thread) CloseHandle(thread);
    if (status < 0) break;
    thread = next;
    perfstats::ThreadTime time;
    time.id = thread_id(thread);
    time.name = ThreadName(thread);
    if (GetThreadTimes(thread, &created, &exited, &kernel, &user)) {
      time.user_ms = FileTimeMs(user);
      time.kernel_ms = FileTimeMs(kernel);
    }
    if (thread_cycles(thread, &cycles)) time.cycles = cycles;
    now.threads.push_back(time);
  }
  return now;
}
