#pragma once

#include "port.h"

#include <regex>
#include <stdexcept>
#include <string>
#include <string_view>

inline std::string lower_ascii(std::string text)
{
    for (char& c : text) {
        if (c >= 'A' && c <= 'Z')
            c += 'a' - 'A';
    }
    return text;
}

inline std::string canonical_origin(const std::string& url)
{
    static const std::regex pattern(R"((https?)://([A-Za-z0-9][A-Za-z0-9.-]{0,252})(?::([0-9]{1,5}))?)");
    std::smatch parts;
    if (!std::regex_match(url, parts, pattern) || (parts[1] == "http" && parts[2] != "127.0.0.1"))
        throw std::invalid_argument("Use http://127.0.0.1 locally or an HTTPS origin.");

    const int default_port = parts[1] == "https" ? 443 : 80;
    const int port = parts[3].matched ? parse_port(parts[3].str()) : default_port;
    return parts[1].str() + "://" + lower_ascii(parts[2].str()) +
           (port == default_port ? "" : ":" + std::to_string(port));
}

inline bool is_https(const std::string& origin)
{
    return origin.compare(0, 8, "https://") == 0;
}
