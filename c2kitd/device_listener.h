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
    DeviceListener(event_base* loop, const std::string& bind, int port,
                   TlsContext tls, std::function<bool(const std::string&)> checkin);

    static TlsContext load_tls(const std::filesystem::path& cert, const std::filesystem::path& key);

private:
    struct Peer {
        TlsSocket socket;
        std::chrono::steady_clock::time_point next_checkin{};
    };

    void accept(evutil_socket_t fd);
    void read(Peer& peer);

    const std::function<bool(const std::string&)> checkin_;
    TlsContext tls_;
    std::unordered_map<bufferevent*, Peer> peers_;
    std::unique_ptr<evconnlistener, decltype(&evconnlistener_free)> listener_{nullptr, &evconnlistener_free};
};
