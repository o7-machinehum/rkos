#include "device_listener.h"

#include <arpa/inet.h>
#include <event2/buffer.h>
#include <event2/event.h>

#include <cstdlib>
#include <ctime>
#include <iostream>

TlsContext DeviceListener::load_tls(const std::filesystem::path& cert, const std::filesystem::path& key)
{
    if (cert.empty() && key.empty())
        return TlsContext(nullptr, &SSL_CTX_free);
    if (cert.empty() || key.empty())
        throw std::runtime_error("Set both tls_cert and tls_key to enable device TLS.");

    auto context = tls_context(TLS_server_method());
    SSL_CTX_set_default_passwd_cb(context.get(), [](char*, int, int, void*) { return 0; });
    if (SSL_CTX_use_certificate_chain_file(context.get(), cert.c_str()) != 1)
        throw std::runtime_error("Could not load device TLS certificate " + cert.string());
    if (SSL_CTX_use_PrivateKey_file(context.get(), key.c_str(), SSL_FILETYPE_PEM) != 1 ||
        SSL_CTX_check_private_key(context.get()) != 1)
        throw std::runtime_error("Could not load a matching device TLS private key from " + key.string());

    const auto* leaf = SSL_CTX_get0_certificate(context.get());
    std::unique_ptr<ASN1_TIME, decltype(&ASN1_TIME_free)> now(
        ASN1_TIME_set(nullptr, std::time(nullptr)), &ASN1_TIME_free);
    if (!now)
        throw std::runtime_error("Could not check the certificate validity period.");
    const int starts = ASN1_TIME_compare(X509_get0_notBefore(leaf), now.get());
    if ((starts != -1 && starts != 0) || ASN1_TIME_compare(X509_get0_notAfter(leaf), now.get()) != 1)
        throw std::runtime_error("Device TLS certificate is expired or not yet valid: " + cert.string());

    return context;
}

DeviceListener::DeviceListener(event_base* loop, const std::string& bind, int port,
                               TlsContext tls, Checkin checkin)
    : checkin_(std::move(checkin)), tls_(std::move(tls))
{
    const auto target = bind + ":" + std::to_string(port);
    sockaddr_in address{};
    address.sin_family = AF_INET;
    address.sin_port = htons(port);
    if (inet_pton(AF_INET, bind.c_str(), &address.sin_addr) != 1)
        throw std::invalid_argument("device_bind must be an IPv4 address.");
    listener_.reset(evconnlistener_new_bind(loop, [](evconnlistener*, evutil_socket_t fd, sockaddr* peer_address, int, void* state) {
        try {
            static_cast<DeviceListener*>(state)->accept(fd, peer_address);
        } catch (const std::exception& error) {
            std::cerr << "Could not accept device: " << error.what() << '\n';
        }
    }, this, LEV_OPT_CLOSE_ON_FREE | LEV_OPT_REUSEABLE, -1,
    reinterpret_cast<const sockaddr*>(&address), sizeof address));
    if (!listener_)
        throw std::runtime_error("Could not listen for devices on " + target);
    std::cout << "Device TLS listener: " << target << std::endl;
}

void DeviceListener::accept(evutil_socket_t fd, const sockaddr* address)
{
    std::unique_ptr<SSL, decltype(&SSL_free)> ssl(peers_.size() < 128 ? SSL_new(tls_.get()) : nullptr, &SSL_free);
    if (!ssl) {
        evutil_closesocket(fd);
        return;
    }

    auto* socket = bufferevent_openssl_socket_new(evconnlistener_get_base(listener_.get()), fd, ssl.get(),
                                                  BUFFEREVENT_SSL_ACCEPTING,
                                                  BEV_OPT_CLOSE_ON_FREE | BEV_OPT_DEFER_CALLBACKS);
    if (!socket) {
        evutil_closesocket(fd);
        return;
    }
    ssl.release();
    char ip[INET_ADDRSTRLEN]{};
    inet_ntop(AF_INET, &reinterpret_cast<const sockaddr_in*>(address)->sin_addr, ip, sizeof ip);
    Peer peer{TlsSocket(socket, &bufferevent_free), ip, {}};
    peers_.emplace(socket, std::move(peer));
    bufferevent_setcb(socket, [](bufferevent* socket, void* state) {
        auto& self = *static_cast<DeviceListener*>(state);
        const auto entry = self.peers_.find(socket);
        if (entry == self.peers_.end())
            return;
        try {
            self.read(entry->second);
        } catch (const std::exception& error) {
            std::cerr << "Device check-in failed: " << error.what() << '\n';
            self.peers_.erase(socket);
        }
    }, nullptr, [](bufferevent* socket, short status, void* state) {
        if (status != BEV_EVENT_CONNECTED)
            static_cast<DeviceListener*>(state)->peers_.erase(socket);
    }, this);
    const timeval handshake_timeout{10, 0};
    bufferevent_set_timeouts(socket, &handshake_timeout, &handshake_timeout);
    bufferevent_setwatermark(socket, EV_READ, 1, device_frame_limit);
    if (bufferevent_enable(socket, EV_READ | EV_WRITE) != 0)
        peers_.erase(socket);
}

void DeviceListener::read(Peer& peer)
{
    auto* socket = peer.socket.get();
    auto* input = bufferevent_get_input(socket);
    std::size_t length = 0;
    std::unique_ptr<char, decltype(&std::free)> line(evbuffer_readln(input, &length, EVBUFFER_EOL_LF), &std::free);
    if (!line) {
        if (evbuffer_get_length(input) >= device_frame_limit)
            peers_.erase(socket);
        return;
    }

    // Older clients still send only the key followed by LF.
    const std::string_view frame(line.get(), length);
    const std::string key(frame.substr(0, device_key_size));
    const auto now = std::chrono::steady_clock::now();
    const bool first = peer.key.empty();
    if (length >= device_frame_limit || now < peer.next_checkin || !valid_token(key) ||
        (!first && key != peer.key) ||
        (length != device_key_size && (length <= device_key_size + 1 || frame[device_key_size] != ' ')) ||
        !checkin_(key, peer.address, first, length > device_key_size ? frame.substr(device_key_size + 1) : "")) {
        peers_.erase(socket);
        return;
    }
    peer.key = key;
    peer.next_checkin = now + std::chrono::seconds(5);
    const timeval timeout{device_checkin_seconds * 3, 0};
    bufferevent_set_timeouts(socket, &timeout, &timeout);
    if (bufferevent_write(socket, device_reply.data(), device_reply.size()) != 0)
        peers_.erase(socket);
}
