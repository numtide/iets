// For macOS: `std::regex` and the order of a `std::unordered_map` of libc++. Nix shows both, and they are not those of libstdc++. So a
// build of Nix with the evaluator has to compile this file with the same library as Nix.

#include <cstddef>
#include <cstdint>
#include <regex>
#include <string>
#include <unordered_map>
#include <vector>

namespace {

enum Status { GOOD, NO_MATCH, INVALID, TOO_LARGE };

struct Expression
{
    std::regex regex;
    std::vector<ptrdiff_t> places;
};

// Another exception ends the program, as an allocation without memory does.
template<class Work>
int status_of(Work work) noexcept
{
    try {
        return work() ? GOOD : NO_MATCH;
    } catch (const std::regex_error & error) {
        return error.code() == std::regex_constants::error_space ? TOO_LARGE : INVALID;
    }
}

void add(std::vector<ptrdiff_t> & places, const std::cmatch & match, const char * text)
{
    for (const auto & group : match) {
        places.push_back(group.matched ? group.first - text : -1);
        places.push_back(group.matched ? group.second - text : -1);
    }
}

}

extern "C" {

int nixcore_regex_new(const char * text, size_t size, Expression ** made, size_t * groups) noexcept
{
    return status_of([&] {
        *made = new Expression{std::regex(text, size, std::regex::extended), {}};
        *groups = (*made)->regex.mark_count();
        return true;
    });
}

void nixcore_regex_free(Expression * expression) noexcept
{
    delete expression;
}

// `builtins.match`, or all matches of `builtins.split`. For each match, the places have the start and the end of all of it and of
// each group, or -1. They stay until the next call.
int nixcore_regex_run(
    Expression * expression, const char * text, size_t size, bool is_whole, const ptrdiff_t ** places, size_t * count) noexcept
{
    auto & [regex, found] = *expression;
    found.clear();
    int status = status_of([&] {
        if (is_whole) {
            std::cmatch match;
            if (!std::regex_match(text, text + size, match, regex))
                return false;
            add(found, match, text);
        } else {
            for (std::cregex_iterator match(text, text + size, regex), end; match != end; ++match)
                add(found, *match, text);
        }
        return true;
    });
    *places = found.data();
    *count = found.size();
    return status;
}

// The numbers of the names in the order of a map that gets them one after the other. The name `i` ends at `ends[i]` in the text.
void nixcore_order_of_names(const char * text, const size_t * ends, uint32_t count, uint32_t * order) noexcept
{
    std::unordered_map<std::string, uint32_t> map;
    size_t start = 0;
    for (uint32_t i = 0; i < count; start = ends[i++])
        map.emplace(std::string(text + start, ends[i] - start), i);
    for (const auto & [name, number] : map)
        *order++ = number;
}

}
