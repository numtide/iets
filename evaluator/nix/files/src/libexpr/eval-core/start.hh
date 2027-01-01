#pragma once
///@file

#include "nix/expr/eval-core.hh"

namespace nix::eval_core {

/** What the program said to `EvalCore::configure`. */
EvalCore::Mode mode();
EvalCore::Restart * restart();
/** It has said nothing, so it is not a program of Nix. */
bool isLibrary();

/**
 * The only list of reasons why Nix evaluates everything itself.
 */
std::optional<std::string> reasonToStayOff(EvalState & state);

/**
 * Why the core keeps no compiled code for the next command. The folder can give another reason.
 */
std::optional<std::string> reasonToKeepNothing(EvalState & state);

struct FreeMemory
{
    /** How many bytes this process can still take at this moment, with what the system can take back. */
    uint64_t free;
    /** How many bytes all processes with this limit can have. */
    uint64_t most;
};

/** For any thread. */
std::optional<FreeMemory> freeMemory();

/**
 * The most bytes for the values of the core: `$_NIX_EVAL_CORE_BYTES`, for tests. 0 if the core decides.
 */
uint64_t mostBytes();

/**
 * How many threads evaluate: `$_NIX_EVAL_CORE_THREADS`, for tests. 0 if the core decides.
 */
uint32_t threadCount();

/**
 * Adds a line to the file `$_NIX_EVAL_CORE_LOG`. Tests need it: both evaluators have the same output, so only this file
 * shows which one did the work.
 */
void logLine(std::string_view line);

bool hasLog();

} // namespace nix::eval_core
