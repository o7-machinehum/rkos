#pragma once

#include <event2/bufferevent_ssl.h>
#include <openssl/ssl.h>

#include <cstddef>
#include <memory>
#include <stdexcept>
#include <string_view>

inline constexpr std::size_t device_key_size = 64;
inline constexpr std::size_t device_frame_limit = 1024;
inline constexpr std::string_view device_reply = "OK\n";
inline constexpr int device_checkin_seconds = 15;

inline bool valid_token(std::string_view token)
{
    return token.size() == device_key_size &&
           token.find_first_not_of("0123456789abcdef") == std::string_view::npos;
}

using TlsContext = std::unique_ptr<SSL_CTX, decltype(&SSL_CTX_free)>;

inline TlsContext tls_context(const SSL_METHOD* method)
{
    TlsContext context(SSL_CTX_new(method), &SSL_CTX_free);
    if (!context || SSL_CTX_set_min_proto_version(context.get(), TLS1_2_VERSION) != 1)
        throw std::runtime_error("Could not initialize TLS.");
    return context;
}

using TlsSocket = std::unique_ptr<bufferevent, decltype(&bufferevent_free)>;
