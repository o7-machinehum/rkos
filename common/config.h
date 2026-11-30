#pragma once

#include <filesystem>
#include <fstream>
#include <map>
#include <stdexcept>
#include <string>
#include <string_view>

class Config {
public:
    explicit Config(const std::filesystem::path& file)
        : file_(std::filesystem::weakly_canonical(std::filesystem::absolute(file)))
    {
        std::ifstream input(file_);
        if (!input)
            throw std::runtime_error("Could not open config file " + file_.string());

        std::size_t line_number = 0;
        for (std::string line; std::getline(input, line);) {
            ++line_number;
            const auto text = trim(line);
            if (text.empty() || text.front() == '#')
                continue;
            const auto equals = text.find('=');
            if (equals == std::string_view::npos)
                throw std::invalid_argument("Expected key=value on config line " + std::to_string(line_number) + ".");
            values_[std::string(trim(text.substr(0, equals)))] = trim(text.substr(equals + 1));
        }
        if (input.bad())
            throw std::runtime_error("Could not read config file " + file_.string());
    }

    const std::string& get(const char* key) const
    {
        const auto value = values_.find(key);
        if (value == values_.end() || value->second.empty())
            throw std::runtime_error("Missing setting " + std::string(key) + " in " + file_.string());
        return value->second;
    }

    std::string optional(const char* key) const
    {
        const auto value = values_.find(key);
        return value == values_.end() ? std::string{} : value->second;
    }

    std::filesystem::path resolve_path(const std::string& value) const
    {
        return value.empty() ? std::filesystem::path{} : file_.parent_path() / value;
    }

private:
    static std::string_view trim(std::string_view value)
    {
        constexpr std::string_view whitespace = " \t\r";
        const auto first = value.find_first_not_of(whitespace);
        if (first == std::string_view::npos)
            return {};
        return value.substr(first, value.find_last_not_of(whitespace) - first + 1);
    }

    std::filesystem::path file_;
    std::map<std::string, std::string> values_;
};
