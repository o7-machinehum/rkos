#pragma once

#include "device_tls.h"

#include <event2/listener.h>

#include <chrono>
#include <filesystem>
#include <functional>
#include <string>
#include <unordered_map>

class DeviceListener {
public:
    using Checkin = std::function<bool(const std::string& key, const std::string& address,
                                       bool first, std::string_view specs)>;

    DeviceListener(event_base* loop, const std::string& bind, int port, TlsContext tls, Checkin checkin);

    static TlsContext load_tls(const std::filesystem::path& cert, const std::filesystem::path& key);

private:
    struct Peer {
        TlsSocket socket;
        std::string address;
        std::string key;
        std::chrono::steady_clock::time_point next_checkin{};
    };

    void accept(evutil_socket_t fd, const sockaddr* address);
    void read(Peer& peer);

    const Checkin checkin_;
    TlsContext tls_;
    std::unordered_map<bufferevent*, Peer> peers_;
    std::unique_ptr<evconnlistener, decltype(&evconnlistener_free)> listener_{nullptr, &evconnlistener_free};
};
