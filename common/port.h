#pragma once

#include <charconv>
#include <stdexcept>
#include <string>

inline int parse_port(const std::string& value)
{
    int port = 0;
    const auto* end = value.data() + value.size();
    const auto result = std::from_chars(value.data(), end, port);
    if (result.ec != std::errc{} || result.ptr != end || port < 1 || port > 65535)
        throw std::invalid_argument("Port must be between 1 and 65535.");
    return port;
}
