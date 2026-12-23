/*
 * Copyright 2020 Google LLC
 *
 */

/*
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and
 * the Alliance for Open Media Patent License 1.0. If the BSD 2 Clause License
 * was not distributed with this source code in the LICENSE file, you can
 * obtain it at www.aomedia.org/license/software. If the Alliance for Open
 * Media Patent License 1.0 was not distributed with this source code in the
 * PATENTS file, you can obtain it at www.aomedia.org/license/patent.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vector>
#include <list>
#include <string>
#include <fstream>
#include <sstream>
#include <chrono>
#include <thread>
#include <set>

#include "common\log.h"
#include "cmd_parser.h"
#include "decoder.h"

#include "common/stream_reader.h"
#include "decoder_creator.h"
#include "sm6test/sm6test.h"

#if (WINAPI_FAMILY == WINAPI_FAMILY_APP)
using namespace Platform;
using namespace Windows::Foundation;
using namespace Windows::Foundation::Collections;
using namespace Windows::Storage::Streams;

using namespace Windows::Storage;
using namespace Platform;
#endif

// For the stream readers (testing/common/tools_common.c). rav1g-dec, which runs this file for its
// -playersmoke, has its own.
#ifndef RAV1G_PLAYER_NO_USAGE_EXIT
extern "C" void usage_exit(void) { exit(EXIT_FAILURE); }
#endif

#if (WINAPI_FAMILY == WINAPI_FAMILY_APP)
static std::string pstos(Platform::String ^ ps) {
  std::string s;
  std::wstring ws(ps->Data());
  s.assign(ws.begin(), ws.end());
  return s;
}
#endif

// The log callback of the capability report and the Shader Model 6 test (testing/sm6test).
static void Sm6LogLine(void* priv, const char* line) {
  (void)priv;
  XB_LOGI << line;
}

// -prepare <list>: words separated by commas, RAV1G_PREPARE_ONLY with their bits: 8, 10, sdr, pq, hlg,
// grain, superres, scaled, core (none of these); with 'all' among them every state, those of the other
// words first (the bits without RAV1G_PREPARE_ONLY). False for a word that is none of them.
static bool ParsePrepare(const std::string& list, uint32_t* prepare) {
  uint32_t bits = 0;
  bool every_state = false;
  size_t start = 0;
  while (true) {
    size_t end = list.find(',', start);
    if (end == std::string::npos) end = list.size();
    const std::string word = list.substr(start, end - start);
    if (word == "8") bits |= RAV1G_PREPARE_BIT_DEPTH_8;
    else if (word == "10") bits |= RAV1G_PREPARE_BIT_DEPTH_10;
    else if (word == "sdr") bits |= RAV1G_PREPARE_DISPLAY_SDR;
    else if (word == "pq") bits |= RAV1G_PREPARE_DISPLAY_PQ;
    else if (word == "hlg") bits |= RAV1G_PREPARE_DISPLAY_HLG;
    else if (word == "grain") bits |= RAV1G_PREPARE_FILM_GRAIN;
    else if (word == "superres") bits |= RAV1G_PREPARE_SUPERRES;
    else if (word == "scaled") bits |= RAV1G_PREPARE_SCALED_REFERENCES;
    else if (word == "all") every_state = true;
    else if (word != "core") return false;
    if (end == list.size()) break;
    start = end + 1;
  }
  *prepare = every_state ? bits : bits | RAV1G_PREPARE_ONLY;
  return true;
}

static void parse_file(const std::string& str, std::vector<one_task>& list) {
  std::ifstream input(str.c_str());
  if (input.is_open()) {
    std::string line;

    while (std::getline(input, line)) {
      if (line[0] == '#') continue;
      std::string ss;
      int brace_is_open = 0;
      list.push_back(one_task(line));
      std::vector<std::string>& current = list.back();
      for (int i = 0; i < line.length(); i++) {
        int s = line[i];
        if (s == '\"') {
          if (brace_is_open) {
            if (ss.length()) current.push_back(ss);
            ss = "";
            brace_is_open = 0;
            continue;
          } else {
            brace_is_open = 1;
            continue;
          }
        }
        if (isspace(s) && !brace_is_open) {
          if (ss.length()) current.push_back(ss);
          ss = "";
          continue;
        }
        ss += (char)s;
      }
      if (ss.length()) current.push_back(ss);
    }
  } else {
    XB_LOGE << "Invalid file path '" << str.c_str() << "'";
  }
}

int Decoders::process_directory(CParameters& params) {
  XB_LOGI << "#######################################";
  XB_LOGI << "# Process directory " << params.GetParams().source_dir_;
  XB_LOGI << "#######################################";
  std::vector<std::string> names;
  std::string search_path = /*read_path_ + "\\" +*/ params.GetParams().source_dir_ + "\\*.*";
  WIN32_FIND_DATAA fd;
  HANDLE hFind = ::FindFirstFileA(search_path.c_str(), &fd);
  if (hFind != INVALID_HANDLE_VALUE) {
    do {
      // read all (real) files in current folder
      // , delete '!' read other 2 default folder . and ..
      if (!(fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)) {
        std::string str(fd.cFileName);
        if (str.substr(str.length() - 4, 4) == ".ivf" || str.substr(str.length() - 4, 4) == ".av1" ||
            str.substr(str.length() - 5, 5) == ".webm" || str.substr(str.length() - 4, 4) == ".obu" ||
            str.substr(str.length() - 4, 4) == ".mp4")
          names.push_back(str);
      }
    } while (::FindNextFileA(hFind, &fd));
    ::FindClose(hFind);
  }
  for (std::vector<std::string>::iterator iter = names.begin(); iter != names.end() && !stop_; iter++) {
    std::string path(params.GetParams().source_dir_);
    if (path.substr(path.length() - 1, 1) != "\\" || path.substr(path.length() - 1, 1) != "/") path += "\\";
    params.GetParamsPtr()->bad_conform_file_ = params.GetParams().bad_conform_dir_ + *iter;
    path += *iter;
    XB_LOGD << "Create decoder for " << params.GetParams().source_file_.c_str();
    params.GetParamsPtr()->source_file_ = path;
    decoder_->Start(&params);
    decoder_->WaitForFinish();
  }
  return 0;
}

Decoders::Decoders(int is_xbox, d3d_resources dx_resources, DisplayCallbacks* display, const char* root_path)
    : is_xbox_(is_xbox), dx_resources_(dx_resources), display_(display), root_path_(root_path ? root_path : "") {}

void Decoders::GetAvailablePaths(std::string& read_path, std::string& write_path, std::string& root_path) {
#if (WINAPI_FAMILY == WINAPI_FAMILY_APP)
  // Packaged sideloads use Device Portal's LocalAppData/LocalState, not loose VS deployment data.
  write_path = read_path = pstos(ApplicationData::Current->LocalFolder->Path);
#else
  read_path = write_path = root_path.empty() ? "./" : root_path;
#endif
}

int Decoders::DecodeLoop() {
  std::string err;
  std::string args_path(_CONFIG_PATH_);
  std::vector<one_task> arg_lists;
  std::string write_path;
  std::string read_path;
  GetAvailablePaths(read_path, write_path, root_path_);
  write_path_ = write_path;
  read_path_ = read_path;
  // What the device reports about itself ("CAPS ..."), once per launch, before anything of the decoder
  // exists (testing/sm6test, docs/test-player.md "Shader Model 6 test").
  Sm6LogCaps(dx_resources_.dx12_device.Get(), Sm6LogLine, NULL);
  std::string full_args_path = read_path + args_path;
  parse_file(full_args_path, arg_lists);
  if (arg_lists.size() == 0) {
    XB_LOGE << "No args were found";
    if (display_) display_->AllJobDoneNotify();
    return -1;
  }
  // -sm6test: not a decoding flag. It may stand on a line of its own or on the line of a stream; the
  // Shader Model 6 test shaders then run once, here, before the pipeline states of the decoder are created
  // ("SM6TEST ..." lines). The flag is taken off the line, and a line that had nothing else is no task: a
  // task file with only -sm6test runs the test and ends.
  //
  // -shaderpick <pick>: the same kind of flag, for the DXC package (docs/test-player.md, "Shader pick"):
  // which of the two bytecodes that package has of every shader the pipeline states of this launch are
  // made of. It holds for the whole launch, whatever line it stands on (the last one counts), as the
  // pipeline states are created once, below.
  bool sm6test = false;
  bool has_tasks = false;
  bool has_shader_pick = false;
  std::string shader_pick;
  // -prepare <list> and -preparetest <mode>: the same kind of flag, for the pipeline states the device
  // compiles at its creation (docs/test-player.md, "Preparing the pipeline states"): 'all' (the default),
  // or words separated by commas (ParsePrepare); the last one counts.
  bool has_prepare = false;
  std::string prepare_list;
  int prepare_test = 0;
  for (std::vector<one_task>::iterator task = arg_lists.begin(); task != arg_lists.end(); task++) {
    for (std::vector<std::string>::iterator arg = task->begin(); arg != task->end();) {
      if (*arg == "-sm6test") {
        sm6test = true;
        arg = task->erase(arg);
      } else if (*arg == "-shaderpick") {
        arg = task->erase(arg);
        has_shader_pick = true;
        shader_pick.clear();
        if (arg != task->end()) {
          shader_pick = *arg;
          arg = task->erase(arg);
        }
      } else if (*arg == "-prepare" || *arg == "-preparetest") {
        const bool test = *arg == "-preparetest";
        arg = task->erase(arg);
        std::string value;
        if (arg != task->end()) {
          value = *arg;
          arg = task->erase(arg);
        }
        if (test) {
          prepare_test = value == "1" ? 1 : value == "2" ? 2 : value == "3" ? 3 : 0;
        } else {
          has_prepare = true;
          prepare_list = value;
        }
      } else {
        arg++;
      }
    }
    if (!task->empty()) has_tasks = true;
  }
  if (sm6test) {
    AV1Decoder::LogMemory(dx_resources_.dx12_device.Get(), "before the Shader Model 6 test");
    Sm6RunTests(dx_resources_.dx12_device.Get(), dx_resources_.dx12_command_queue.Get(), Sm6LogLine, NULL);
    AV1Decoder::LogMemory(dx_resources_.dx12_device.Get(), "after the Shader Model 6 test");
  }
  // -shaderpick: before the pipeline states. The library logs the pick ("SHADERSET ...", "SHADERPICK ...")
  // when it creates them. An invalid pick ends the launch before any task runs.
  if (has_shader_pick) {
    XB_LOGI << "Shader pick (-shaderpick): " << (shader_pick.empty() ? "(empty)" : shader_pick.c_str());
    if (shader_pick.empty() || rav1g_set_shader_pick(shader_pick.c_str()) != RAV1G_STATUS_OK) {
      XB_LOGE << "-shaderpick " << shader_pick << " is not allowed: "
              << (shader_pick.empty() ? "it needs a pick, od=<list>,dxc=<list>" : rav1g_last_error());
      XB_LOGE << "No task was run. Bye";
      if (display_) display_->AllJobDoneNotify();
      return -1;
    }
  }
  if (!has_tasks) {
    XB_LOGI << "No decoding tasks" << (sm6test ? " after -sm6test" : "") << ". Bye";
    if (display_) display_->AllJobDoneNotify();
    return 0;
  }
  // Which library this player has behind rav1g.h, for the logs of timing runs.
  XB_LOGI << "LIBRARY " << rav1g_version();
  // The decoder's own log lines (MEMORY ...) go to the player's log, from the pipeline states on.
  rav1g_set_log_callback(AV1Decoder::LogLine, NULL);
  AV1Decoder::LogMemory(dx_resources_.dx12_device.Get(), "before the pipeline states");
  // -preparetest: before the device, whose creation reads it.
  if (prepare_test) {
    XB_LOGI << "PREPARETEST " << prepare_test << ": the pipeline states are compiled on demand";
    av1_set_pipeline_prepare_test(prepare_test);
  }
  // The decoder's device: the player's D3D12 device with the pipeline states of the decoder. The player
  // has no queue for it (PlayerWindow::Run): the decoder makes its own. With -prepare only the states it
  // names are compiled here (or those first, with 'all'); a decoder creation compiles what its stream
  // needs of the others.
  Rav1gDeviceSettings device_settings;
  memset(&device_settings, 0, sizeof(device_settings));
  device_settings.pipeline_threads = CREATE_SHADERS_THREAD_CNT;
  if (has_prepare && !ParsePrepare(prepare_list, &device_settings.prepare)) {
    XB_LOGE << "-prepare " << prepare_list << ": a list of all, 8, 10, sdr, pq, hlg, grain, superres, scaled, core";
    XB_LOGE << "No task was run. Bye";
    if (display_) display_->AllJobDoneNotify();
    return -1;
  }
  if (has_prepare) XB_LOGI << "Pipeline states prepared (-prepare): " << prepare_list;
  dx_resources_.decoder_device = rav1g_device_create_with_settings(
      dx_resources_.dx12_device.Get(), dx_resources_.dx12_command_queue.Get(), &device_settings);
  if (!dx_resources_.decoder_device) {
    XB_LOGE << "Unable to create compute shaders: " << rav1g_last_error();
    // Nothing can be decoded in this launch: it ends here, as it does behind the last task.
    XB_LOGE << "No task was run. Bye";
    if (display_) display_->AllJobDoneNotify();
    return -1;
  }
  // Wait without raising worker priority so the first memory sample includes all prepared states
  // (about 84 MiB on the console). Decoder creation reports failures only for states it needs.
  rav1g_device_wait_pipelines(dx_resources_.decoder_device);
  AV1Decoder::LogMemory(dx_resources_.dx12_device.Get(), "after the pipeline states");
  decoder_ = std::shared_ptr<AV1Decoder>(new AV1Decoder(dx_resources_, display_, &stop_decode_));
  for (std::vector<one_task>::iterator iter = arg_lists.begin(); iter != arg_lists.end() && !stop_; iter++) {
    // check if line is not empty
    if (iter->empty()) continue;
    CParameters params(read_path.c_str(), write_path.c_str());
    int ret = params.Parse(*iter, err);
    if (ret || !err.empty()) {
      XB_LOGE << "Invalid arguments string. " << err;
      continue;
    }
    if (params.GetParams().isDirectory_) {
      if (params.GetParams().conformance_) {
        params.GetParamsPtr()->bad_conform_dir_ = params.GetParamsPtr()->source_dir_ + "\\trg\\";
        params.GetParamsPtr()->source_dir_ += "\\src";
      }
      process_directory(params);
    } else {
      XB_LOGD << "Run decoder for " << params.GetParams().source_file_.c_str();
      decoder_->Start(&params);
      decoder_->WaitForFinish();
      int a = 0;
    }
  }
  // finished all tasks
  decoder_.reset();
  if (display_) display_->AllJobDoneNotify();
  rav1g_device_destroy(dx_resources_.decoder_device);
  dx_resources_.decoder_device = 0;
  return 0;
}
