#pragma once
///@file

#include "nix/util/types.hh"

namespace nix {

/**
 * Allows the evaluator core to use several threads. If it cannot go on, this program begins again without it, as long
 * as the user cannot see that. With arguments that name an input which exists one time, there is only one thread.
 *
 * @see EvalCore::Restart
 */
void allowParallelEvalCore(std::string_view programName, const Strings & args);

/**
 * For a session: the user sees each step, so the program cannot begin again.
 */
void forbidParallelEvalCore();

} // namespace nix
