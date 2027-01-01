#pragma once
///@file

#include "exchange.hh"

namespace nix::eval_core {

/** The number of a value of the peer is the only variable of its `Env`. */
inline uint64_t numberOf(const Env & env)
{
    return reinterpret_cast<uint64_t>(env.values[0]);
}

/** All values of the peer that are not evaluated have this expression. */
struct ExprForcePeer : Expr
{
    Exchange & exchange;

    ExprForcePeer(Exchange & exchange)
        : exchange(exchange)
    {
    }

    void eval(EvalState & state, Env & env, Value & v) override;

    void show(const SymbolTable &, std::ostream & str) const override
    {
        str << "«value of the evaluator core»";
    }

    void bindVars(EvalState &, const std::shared_ptr<const StaticEnv> &) override {}
};

/** The body of all functions of the peer. */
struct ExprCallPeer : Expr
{
    Exchange & exchange;
    ExprLambda * lambda = nullptr;

    ExprCallPeer(Exchange & exchange)
        : exchange(exchange)
    {
    }

    void eval(EvalState & state, Env & env, Value & v) override;

    void show(const SymbolTable &, std::ostream & str) const override
    {
        str << "«function of the evaluator core»";
    }

private:
    Value & argument(EvalState & state, Env & env);
};

/** The default value of an argument. The peer has the real one: here its variable is only absent. */
struct ExprPeerDefault : Expr
{
    Value * maybeThunk(EvalState &, Env &) override;

    void show(const SymbolTable &, std::ostream & str) const override
    {
        str << "...";
    }
};

} // namespace nix::eval_core
