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

#if WINAPI_FAMILY_PARTITION(WINAPI_PARTITION_DESKTOP)
#include <winternl.h>
#include <tlhelp32.h>
#else
// The headers hide these from an app. The system has them for one, too, and the test player links with kernel32.lib
// and ntdll.lib.
extern "C" {
typedef int THREADINFOCLASS;
struct THREADENTRY32 {
  DWORD dwSize, cntUsage, th32ThreadID, th32OwnerProcessID;
  LONG tpBasePri, tpDeltaPri;
  DWORD dwFlags;
};
enum { TH32CS_SNAPTHREAD = 4 };
__declspec(dllimport) BOOL WINAPI QueryProcessCycleTime(HANDLE process, PULONG64 cycles);
__declspec(dllimport) BOOL WINAPI QueryThreadCycleTime(HANDLE thread, PULONG64 cycles);
__declspec(dllimport) HANDLE WINAPI CreateToolhelp32Snapshot(DWORD flags, DWORD process);
__declspec(dllimport) BOOL WINAPI Thread32First(HANDLE snapshot, THREADENTRY32* entry);
__declspec(dllimport) BOOL WINAPI Thread32Next(HANDLE snapshot, THREADENTRY32* entry);
__declspec(dllimport) LONG NTAPI NtQueryInformationThread(HANDLE thread, THREADINFOCLASS what, PVOID data, ULONG size,
                                                          PULONG written);
}
#endif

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

// The description of a thread (SetThreadDescription; Rust gives its threads' names there), or the module its code
// starts in.
static inline std::string ThreadName(HANDLE thread) {
  PWSTR wide = nullptr;
  std::string name;
  if (SUCCEEDED(GetThreadDescription(thread, &wide)) && wide) {
    for (const wchar_t* c = wide; *c; ++c) name.push_back(*c < 128 ? (char)*c : '?');
    LocalFree(wide);
  }
  if (!name.empty()) return name;
  void* start = nullptr;
  const THREADINFOCLASS start_address = (THREADINFOCLASS)9;  // ThreadQuerySetWin32StartAddress
  if (NtQueryInformationThread(thread, start_address, &start, sizeof(start), nullptr) < 0) start = nullptr;
  return "(" + ModuleOf(start) + ")";
}

static inline double FileTimeMs(const FILETIME& t) {
  return (double)(((uint64_t)t.dwHighDateTime << 32) | t.dwLowDateTime) / 10000.0;
}

static inline perfstats::ProcessTime ReadProcessTime() {
  perfstats::ProcessTime now;
  FILETIME created, exited, kernel, user;
  // These two are counted at the scheduler's clock interrupts: a thread that starts its work at a timer's interrupt
  // is counted too often or too rarely. The cycles are exact.
  if (GetProcessTimes(GetCurrentProcess(), &created, &exited, &kernel, &user)) {
    now.user_ms = FileTimeMs(user);
    now.kernel_ms = FileTimeMs(kernel);
  }
  ULONG64 cycles = 0;
  if (QueryProcessCycleTime(GetCurrentProcess(), &cycles)) now.cycles = cycles;
  LARGE_INTEGER ticks, frequency;
  QueryPerformanceCounter(&ticks);
  QueryPerformanceFrequency(&frequency);
  now.clock_ms = (double)ticks.QuadPart * 1000.0 / (double)frequency.QuadPart;
  now.clock_cycles = __rdtsc();

  const HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
  if (snapshot == INVALID_HANDLE_VALUE) return now;
  THREADENTRY32 entry;
  entry.dwSize = sizeof(entry);
  const DWORD process = GetCurrentProcessId();
  for (BOOL more = Thread32First(snapshot, &entry); more; more = Thread32Next(snapshot, &entry)) {
    if (entry.th32OwnerProcessID != process) continue;
    HANDLE thread = OpenThread(THREAD_QUERY_INFORMATION, FALSE, entry.th32ThreadID);
    if (!thread) thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, FALSE, entry.th32ThreadID);
    if (!thread) continue;
    perfstats::ThreadTime time;
    time.id = entry.th32ThreadID;
    time.name = ThreadName(thread);
    if (GetThreadTimes(thread, &created, &exited, &kernel, &user)) {
      time.user_ms = FileTimeMs(user);
      time.kernel_ms = FileTimeMs(kernel);
    }
    if (QueryThreadCycleTime(thread, &cycles)) time.cycles = cycles;
    CloseHandle(thread);
    now.threads.push_back(time);
  }
  CloseHandle(snapshot);
  return now;
}
