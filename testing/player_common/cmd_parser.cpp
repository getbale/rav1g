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

#include "cmd_parser.h"
#include "common/stage_dump.h"
#include <stdio.h>
#include <stdlib.h>
#include <map>

int CParameters::Parse(one_task& args, std::string& Err) {
  const ParamStruct avaiting[] = {
      {"i", atString, anAtLeastOne, "source file path", "", &params_.source_file_},
      {"o", atString, anOptional, "target YUV file path", "output", &params_.target_file_},
      {"dir", atString, anAtLeastOne, "source directory", "", &params_.source_dir_},
      {"t", atInt, anOptional,
       "threads that parse; 0 or no flag: the library's default for the frame size (1 up to 2560x1440, 2 above)", "",
       &params_.threads_},
      {"loop", atInt, anOptional, "loops", "", &params_.loops_},
      {"limit", atInt, anOptional, "decoding frame limit", "", &params_.limit_},
      {"progress", atSingle, anOptional, "show decoding time for each frame", "", &params_.progress_},
      {"memstats", atSingle, anOptional,
       "memory statistics (docs/memory.md): MEMSTATS lines behind the drain of the task, what the frames used of "
       "the pools and buffers that hold a worst case, the frame buffers out of their pool, the bytes the CPU "
       "writes for a frame; with -progress a line for every frame. Same output",
       "", &params_.memstats_},
      {"save_md5", atString, anOptional, "Save md5 for each frame", "", &params_.save_md5_},
      {"annexb", atSingle, anOptional, "Read a length-delimited AV1 Annex B stream", "", &params_.annexb_},
      {"md5_frame_check", atSingle, anOptional, "Calculate md5 for each frame & compare it with md5 file", "",
       &params_.md5_frame_check_},
      {"start", atInt, anOptional, "Start from frame No", "", &params_.start_frame_},
      {"save_wrong_yuv", atString, anOptional,
       "with -md5_frame_check: write each frame whose md5 differs to <dir>/<stream>_<frame>.yuv", "",
       &params_.save_wrong_yuv_},
      {"dumpstages", atString, anOptional,
       "frame list like 0,3,10-12 (decoding order, hidden frames count): write the buffers behind every GPU "
       "stage of these frames to <dumpdir>/<stream>_f<n>.stages",
       "", &params_.dumpstages_},
      {"dumpdir", atString, anOptional, "directory of -dumpstages under LocalState, default /dumps", "",
       &params_.dumpdir_},
      {"intrasteptime", atString, anOptional,
       "frame list like 0,3,10-12 (decoding order, the no= of GPUTIME frame lines): a GPU timestamp behind "
       "every intra wavefront step of these frames, STEPTIME lines in the log after the task",
       "", &params_.intrasteptime_},
      {"intrastepmin", atInt, anOptional, "time the intra steps of every frame with more than this many steps",
       "", &params_.intrastepmin_},
      {"frate", atInt, anOptional,
       "Frame rate. 0 - webm header framerate(for webm only), -1 - maximum frate, default 0", "", &params_.frate_},
      {"dropinfo", atSingle, anOptional, "Show all drops", "", &params_.show_drops_},
      {"queue_size", atInt, anOptional, "Player frame queue size. Default 16", "", &params_.player_queue_size_},
      {"conformance", atSingle, anOptional, "Do conformance test for directory", "", &params_.conformance_},
      {"try10x3", atSingle, anOptional, "Use 10_10_10_2 display mode. Default false", "", &params_.hdr10x3_},
      {"r", atSingle, anOptional, "Recreate decoder for every file", "", &params_.recreate_},
      {"gputime", atSingle, anOptional, "per-stage GPU/CPU timing, summary in the log", "", &params_.gputime_},
      {"gputimedetail", atSingle, anOptional,
       "-gputime with the inter prediction breakdown: a timestamp behind every section, work counters", "",
       &params_.gputimedetail_},
      {"gputimeisolate", atSingle, anOptional,
       "-gputimedetail with a UAV barrier and a timestamp behind every inter dispatch (same output, slower)", "",
       &params_.gputimeisolate_},
      {"nopresent", atSingle, anOptional, "release decoded frames without presenting them", "",
       &params_.nopresent_},
      {"output", atString, anOptional,
       "the output images: planes (default), p010 or nv12 (one NV12 or P010 texture that shaders may write), "
       "p010-copy (one that they may not); the semi-planar kinds are not presented",
       "", &params_.output_},
      {"interop", atSingle, anOptional,
       "the semi-planar output in textures a D3D11 device creates and D3D12 opens, with a wait on the decoder's "
       "shared fence in D3D11 for every frame",
       "", &params_.interop_},
      {"cdefv2", atSingle, anOptional, "CDEF through cdef_filter_v3.hlsl, the only CDEF (accepted, changes nothing)",
       "", &params_.cdefv2_},
      {"displaypass", atString, anOptional,
       "WxH: the display pass (Rav1gSettings::display) writes P010 images of that size, downscaled and tone-mapped (no md5)",
       "", &params_.displaypass_},
      {"displaydepth", atInt, anOptional, "the display pass's codes: 10 P010, 8 NV12, 0 the decoder's depth", "",
       &params_.displaydepth_},
      {"displaydither", atInt, anOptional,
       "the display pass's last quantisation: 0 dithered for NV12 (default), 1 rounded, 2 dithered for P010 too", "",
       &params_.displaydither_},
      {"displayfixedpeak", atSingle, anOptional,
       "A/B: the display pass tone-maps PQ from the configured peak (1000 nits), its HDR metadata ignored", "",
       &params_.displayfixedpeak_},
      {"displaybilinearchroma", atSingle, anOptional,
       "A/B: the display pass reads the input chroma bilinearly (before interface 3), not with the Catmull-Rom cubic",
       "", &params_.displaybilinearchroma_},
      {"intraopt", atSingle, anOptional, "optimized intra shaders, the only ones (accepted, changes nothing)", "",
       &params_.intraopt_},
      {"slots", atInt, anOptional,
       "decoder pipeline slots (frames in flight), 2..4. Default: four above 2560x1440, otherwise one "
       "more than frames in parse",
       "", &params_.slots_},
      {"parseframes", atInt, anOptional,
       "frames whose parse may run at the same time, 1..4 and at most the threads (-t); 0 or no flag: the library's "
       "default for the frame size, 1 up to 2560x1440 and 2 above (same output)",
       "", &params_.parse_frames_},
      {"fitsize", atSingle, anOptional,
       "create the decoder for the stream's size and bit depth (the default)", "fitsize", &params_.fitsize_},
      {"nofitsize", atSingle, anOptional, "create the decoder for 4096x2176 10-bit whatever the stream's size is",
       "fitsize", &params_.nofitsize_},
      {"lowmem", atSingle, anOptional,
       "smaller decoder: shared back buffer, mode info pool at half, smaller coefficient pool (same output)", "",
       &params_.lowmem_},
      {"lowmemparts", atInt, anOptional,
       "memory reductions in effect: 1 shared back buffer + 2 mode info pool at half + 4 smaller coefficient pool "
       "+ 32 frame buffer bound at the recording (with 1: one frame buffer less with three slots; not in -lowmem). "
       "Default: 1, and all of them (39) for a decoder above 1920x1088; with 2 and 4 the pools start smaller still. "
       "1 for the pools of the worst case, 0 for none",
       "", &params_.lowmem_parts_},
      {"alllayers", atSingle, anOptional,
       "a stream with spatial layers: output the frame of every layer of a temporal unit (default: one frame "
       "per temporal unit, the highest layer it has)",
       "", &params_.all_layers_},
      {"oppoint", atInt, anOptional, "a stream with layers: decode operating point n of its sequence header. Default 0",
       "", &params_.oppoint_},
      {"noguard", atSingle, anOptional,
       "create the decoder without the memory budget guard (a creation that does not fit loses the D3D12 device)",
       "", &params_.noguard_},
      {"headroom", atInt, anOptional,
       "the MiB the decoder's budget guard should leave free behind the decoder (Rav1gSettings::memory_headroom); "
       "a decoder that would leave less is created with fewer slots and frames in parse. Default 0: the "
       "library's 128; 48 or less: only the margin of the guard, as up to package 0.2.156",
       "", &params_.headroom_mib_},
      {"budget", atInt, anOptional,
       "where the system gives the app no memory limit (rav1g-dec -playersmoke): model one, this many MiB above "
       "what the app uses without a decoder, for the decoder's budget guard. Ignored in the app",
       "", &params_.budget_mib_},
      {"retain", atInt, anOptional,
       "with -budget: a destroyed decoder leaves up to this many MiB charged to the app until the next decoder "
       "exists, as the console does",
       "", &params_.retain_mib_},
      {"parseopt", atString, anOptional,
       "the switches of rav1d's parse, separated by commas (same output): nolfmask, rav1d leaves out the masks "
       "of its own loop filter; tilethread, a tile stays on its thread between its superblock rows; gpucdef, "
       "the GPU writes the CDEF lists; gpugrid, the GPU builds the mode info grid and also writes the CDEF lists. "
       "These four are on by default. Naming any of them, none or default selects them explicitly. "
       "Use nolfmask,tilethread,gpucdef for the sink-written grid. time, with -gputime the calls of the sink are "
       "timed, adds to the selection.",
       "", &params_.parseopt_},
      {"continue_on_error", atSingle, anOptional,
       "after a decode call that fails, go on with the next temporal unit in the same decoder instead of "
       "ending the task, as an application does with a damaged stream; the log counts the errors",
       "", &params_.continue_on_error_}};
  params_.command_line_ = args.command_line_;
  const int list_length = sizeof(avaiting) / sizeof(ParamStruct);
  bool has_value[list_length] = {false};
  Err = "";
  for (std::vector<std::string>::iterator iter = args.begin(); iter != args.end(); iter++) {
    const char* cur = iter->c_str();
    int par;
    for (par = 0; par < list_length; par++) {
      if (cur[0] != '-') {
        int i = (int)(iter - args.begin());
        GetHelp(i, iter->c_str(), Err, avaiting, list_length);
        return i;
      }
      if (strcmp(&cur[1], avaiting[par].arg_name) == 0) {
        switch (avaiting[par].type) {
          case atString:
            iter++;
            *static_cast<std::string*>(avaiting[par].pValue) += *iter;
            break;
          case atSingle:
            *static_cast<bool*>(avaiting[par].pValue) = true;
            break;
          case atInt:
            iter++;
            *static_cast<int*>(avaiting[par].pValue) = atoi(iter->c_str());
            break;
        }
        has_value[par] = true;
        break;
      }
    }
    if (par == list_length) {
      int i = (int)(iter - args.begin());
      GetHelp(i, iter->c_str(), Err, avaiting, list_length);
      return i;
    }
  }
  int oneof = 0;
  std::vector<int> idxs;
  std::map<std::string, int> exclusives;
  for (int i = 0; i < list_length; i++) {
    if (avaiting[i].need == anMandatory && !has_value[i]) {
      Err += "You MUST specify arg ";
      Err += avaiting[i].arg_name;
      Err += " value.\nUse \n";
      GetHelp(0, 0, Err, avaiting, list_length);
      return -1;
    } else if (avaiting[i].need == anAtLeastOne) {
      idxs.push_back(i);
      if (has_value[i]) oneof++;
    }
    if (strlen(avaiting[i].exclusive) && has_value[i]) {
      std::map<std::string, int>::iterator iter = exclusives.find(avaiting[i].exclusive);
      if (iter != exclusives.end()) {
        Err += "You can't use following args together: ";
        Err += "\"";
        Err += avaiting[iter->second].arg_name;
        Err += "\" ";
        Err += "\"";
        Err += avaiting[i].arg_name;
        Err += "\"";
        return -1;
      }
      exclusives.insert(std::pair<std::string, int>(avaiting[i].exclusive, i));
    }
  }
  if (!idxs.empty() && !oneof) {
    Err += "You MUST specify at least one of the following args: ";
    for (std::vector<int>::iterator iter = idxs.begin(); iter < idxs.end(); iter++) {
      Err += avaiting[*iter].arg_name;
      Err += ", ";
    }
    Err += "\nUse \n";
    GetHelp(0, 0, Err, avaiting, list_length);
    return -1;
  }

  // -parseopt: words separated by commas; a word that is none of them is an error of the task. A word
  // that names a default switch, none or default selects the default switches explicitly;
  // time adds to the selection
  // (rav1g::ParserOptions::from_words reads the list the same way).
  params_.parser_options_ = 0;
  bool ways_named = false;
  for (size_t at = 0; at <= params_.parseopt_.size() && !params_.parseopt_.empty();) {
    size_t end = params_.parseopt_.find(',', at);
    if (end == std::string::npos) end = params_.parseopt_.size();
    const std::string word = params_.parseopt_.substr(at, end - at);
    if (word == "time") {
      params_.parser_options_ |= PLAYER_PARSEOPT_TIME_CALLS;
    } else if (word == "ownlists") {  // THROWAWAY
      params_.parser_options_ |= 8192;
    } else if (word == "gpugrid") {
      params_.parser_options_ |= PLAYER_PARSEOPT_GPU_GRID;
      ways_named = true;
    } else if (word == "gpucdef") {
      params_.parser_options_ |= PLAYER_PARSEOPT_GPU_CDEF_LISTS;
      ways_named = true;
    } else if (word == "nolfmask") {
      params_.parser_options_ |= PLAYER_PARSEOPT_NO_LF_MASKS;
      ways_named = true;
    } else if (word == "tilethread") {
      params_.parser_options_ |= PLAYER_PARSEOPT_TILE_KEEPS_THREAD;
      ways_named = true;
    } else if (word == "default") {
      params_.parser_options_ |= PLAYER_PARSEOPT_DEFAULT;
      ways_named = true;
    } else if (word == "none") {
      ways_named = true;
    } else {
      Err += "-parseopt takes nolfmask, tilethread, gpucdef, time, gpugrid, default or none, "
             "separated by commas, not \"";
      Err += word;
      Err += "\"";
      return -1;
    }
    at = end + 1;
  }
  if (!ways_named) params_.parser_options_ |= PLAYER_PARSEOPT_DEFAULT;

  // -output: the kind of the output images. -interop is the semi-planar kind in textures of D3D11. Neither
  // has the planes the player's display reads, so their frames are released as with -nopresent.
  if (params_.output_.empty() || params_.output_ == "planes" || params_.output_ == "planar") {
    params_.semi_planar_ = 0;
  } else if (params_.output_ == "p010" || params_.output_ == "nv12") {
    params_.semi_planar_ = 1;
  } else if (params_.output_ == "p010-copy" || params_.output_ == "nv12-copy") {
    params_.semi_planar_ = 2;
  } else {
    Err += "-output takes planes, p010 (or nv12) or p010-copy.";
    return -1;
  }
  if (params_.interop_ && !params_.semi_planar_) params_.semi_planar_ = 1;
  if (params_.semi_planar_) {
    if (params_.hdr10x3_) {
      Err += "-try10x3 does not go with the semi-planar output (-output p010, -interop).";
      return -1;
    }
    params_.nopresent_ = true;
  }

  // A displayed frame stays held until its replacement arrives. Headless output needs only one.
  const int min_queue = params_.nopresent_ ? 1 : 2;
  if (params_.player_queue_size_ < min_queue) {
    Err += "-queue_size must be at least " + std::to_string(min_queue) +
           (params_.nopresent_ ? " with -nopresent." : " when presenting frames.");
    return -1;
  }
  // -slots: 0 is what Reset() leaves, and means that the task did not say: the library then gives the
  // decoder its default slots, subject to the budget guard.
  params_.slots_given_ = params_.slots_ != 0;
  if (params_.slots_given_ && (params_.slots_ < PLAYER_SLOTS_MIN || params_.slots_ > PLAYER_SLOTS_MAX)) {
    // Refused, not clamped: a timing run must not report numbers for a slot count nobody asked for.
    char ss[96];
    sprintf(ss, "-slots %d is not allowed: the decoder takes %d to %d slots.", params_.slots_, PLAYER_SLOTS_MIN,
            PLAYER_SLOTS_MAX);
    Err += ss;
    return -1;
  }
  if (params_.parse_frames_ < 0 || params_.parse_frames_ > PLAYER_PARSE_FRAMES_MAX) {
    char ss[128];
    sprintf(ss, "-parseframes %d is not allowed: 1 to %d frames in parse, or 0 for the library's default.",
            params_.parse_frames_, PLAYER_PARSE_FRAMES_MAX);
    Err += ss;
    return -1;
  }
  // -t: 0 is what Reset() leaves: the library's default for the frame size.
  if (params_.threads_ < 0) params_.threads_ = 0;

  if (params_.lowmem_parts_ != PLAYER_LOWMEM_DEFAULT &&
      (params_.lowmem_parts_ < 0 || (params_.lowmem_parts_ & ~PLAYER_LOWMEM_PARTS) != 0)) {
    char ss[112];
    sprintf(ss, "-lowmemparts %d is not allowed: the sum of 1, 2, 4 and 32, at most %d.", params_.lowmem_parts_,
            PLAYER_LOWMEM_PARTS);
    Err += ss;
    return -1;
  }
  if (!params_.intrasteptime_.empty() && !ParseStageDumpFrames(params_.intrasteptime_, &params_.step_frames_)) {
    Err += "-intrasteptime " + params_.intrasteptime_ + " is not a frame list like 0,3,10-12 of at most 256 frames.";
    return -1;
  }
  if (params_.intrastepmin_ < -1) params_.intrastepmin_ = -1;
  if (!params_.dumpstages_.empty() && !ParseStageDumpFrames(params_.dumpstages_, &params_.dump_frames_)) {
    Err += "-dumpstages " + params_.dumpstages_ + " is not a frame list like 0,3,10-12 of at most 256 frames.";
    return -1;
  }
  // The inter breakdown is part of the timing run.
  params_.gputime_detail_ = params_.gputimeisolate_ ? 2 : params_.gputimedetail_ ? 1 : 0;
  if (params_.gputime_detail_) params_.gputime_ = true;
  if (params_.dumpdir_.empty()) params_.dumpdir_ = "/dumps";
  params_.dumpdir_ = write_root_path_ + params_.dumpdir_;
  // -lowmem is all parts; -lowmemparts alone says exactly which ones (0: none); neither: the library's default for the decoder's size.
  if (params_.lowmem_) params_.lowmem_parts_ = PLAYER_LOWMEM_ALL;
  // The defaults that have an opt-out flag. -fitsize is still accepted and changes nothing; giving a
  // flag together with its opposite was refused above. -cdefv2 is accepted and changes nothing.
  params_.fitsize_ = !params_.nofitsize_;

  params_.isDirectory_ = (params_.source_file_.empty() && !params_.source_dir_.empty());
  params_.isSubList_ = (params_.source_file_.empty() && params_.source_dir_.empty() && !params_.view_list_.empty());
  params_.needReadBack_ = !params_.target_file_.empty() || params_.md5_ || params_.md5_frame_check_ ||
                          !params_.save_md5_.empty() || params_.conformance_ || params_.noninterop_;
  if (!params_.source_file_.empty()) params_.source_file_ = read_root_path_ + params_.source_file_;
  if (!params_.target_file_.empty()) params_.target_file_ = write_root_path_ + params_.target_file_;
  if (!params_.source_dir_.empty()) params_.source_dir_ = read_root_path_ + params_.source_dir_;
  if (!params_.save_md5_.empty()) params_.save_md5_ = write_root_path_ + params_.save_md5_;
  if (!params_.save_wrong_yuv_.empty()) params_.save_wrong_yuv_ = write_root_path_ + params_.save_wrong_yuv_;
  if (params_.conformance_) {
    params_.frate_ = -1;
    params_.md5_ = true;
  }
  return 0;
}

void CParameters::Reset() {
  params_.source_file_.clear();
  params_.source_dir_.clear();
  params_.bad_conform_dir_.clear();
  params_.view_list_.clear();
  params_.use_log_.clear();
  params_.save_wrong_yuv_.clear();
  params_.save_md5_.clear();
  params_.dumpstages_.clear();
  params_.dumpdir_.clear();
  params_.dump_frames_.clear();
  params_.intrasteptime_.clear();
  params_.step_frames_.clear();
  params_.intrastepmin_ = -1;
  params_.isDirectory_ = false;
  params_.isSubList_ = false;
  params_.showIt_ = false;
  // 0: the task has no -t; the library's default for the frame size.
  params_.threads_ = 0;
  params_.loops_ = 1;
  params_.limit_ = -1;
  params_.progress_ = false;
  params_.memstats_ = false;
  params_.start_frame_ = 0;
  params_.frate_ = 0;
  params_.needReadBack_ = false;
  params_.md5_ = false;
  params_.md5_frame_check_ = false;
  params_.annexb_ = false;
  params_.scheme_ = 0;
  params_.player_queue_size_ = PLAYER_QUEUE_SIZE;
  params_.extra_fb_num_ = 0;
  params_.dec_task_queue_depth_ = 6;
  params_.hdr10x3_ = 0;
  params_.autoSyncAu_ = false;
  params_.nonwait_sync_ = false;
  params_.rawDecode_ = false;
  params_.show_drops_ = false;
  params_.conformance_ = false;
  params_.noninterop_ = false;
  params_.recreate_ = false;
  params_.gputime_ = false;
  params_.gputimedetail_ = false;
  params_.gputimeisolate_ = false;
  params_.gputime_detail_ = 0;
  params_.nopresent_ = false;
  params_.output_.clear();
  params_.interop_ = false;
  params_.semi_planar_ = 0;
  params_.cdefv2_ = false;
  params_.displaypass_.clear();
  params_.displaydepth_ = 0;
  params_.displaydither_ = 0;
  params_.displayfixedpeak_ = false;
  params_.displaybilinearchroma_ = false;
  params_.intraopt_ = false;
  // 0: the task has no -slots (Parse() makes the default of it).
  params_.slots_ = 0;
  params_.slots_given_ = false;
  params_.parse_frames_ = PLAYER_PARSE_FRAMES_DEFAULT;
  params_.fitsize_ = true;
  params_.nofitsize_ = false;
  params_.lowmem_ = false;
  params_.lowmem_parts_ = PLAYER_LOWMEM_DEFAULT;
  params_.noguard_ = false;
  params_.headroom_mib_ = 0;
  params_.budget_mib_ = -1;
  params_.retain_mib_ = 0;
  params_.continue_on_error_ = false;
  params_.parseopt_.clear();
  params_.parser_options_ = PLAYER_PARSEOPT_DEFAULT;
  params_.all_layers_ = false;
  params_.oppoint_ = 0;
}

void CParameters::GetHelp(int pos, const char* arg, std::string& errMsg, const ParamStruct* arr, int size) {
  if (arg) {
    char ss[128];
    sprintf(ss, "Invalid command string.\nError in arg %d (%s).\nUse \n", pos, arg);
    errMsg += ss;
  }
  errMsg += "{-i <source file path> | -dir <source directory>}\n";
  for (int i = 2; i < size; i++) {
    const ParamStruct& item = arr[i];
    errMsg += " [-";
    errMsg += item.arg_name;
    if (item.type != atSingle) {
      errMsg += " <";
      errMsg += item.descr;
      errMsg += ">";
    }
    errMsg += "]";
    if (item.type == atSingle) {
      errMsg += "\t";
      errMsg += item.descr;
    }
    errMsg += "\n";
  }
  // Handled before the task lines are parsed (decoder_creator.cpp), so it is not in the list above.
  errMsg += " [-sm6test]\tShader Model 6 test before the tasks; may be the only thing on its line\n";
  errMsg += " [-shaderpick <pick>]\tthe shader-pick package: od=<list>,dxc=<list>, the bytecode of the named shaders "
            "in this launch (docs/test-player.md); may be the only thing on its line\n";
  errMsg += "\n";
}
