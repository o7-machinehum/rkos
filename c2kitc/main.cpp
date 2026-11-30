#include "device_tls.h"
#include "port.h"
#include "config.h"

#include <arpa/inet.h>
#include <event2/dns.h>
#include <event2/event.h>
#include <nlohmann/json.hpp>
#include <openssl/x509v3.h>
#include <sys/sysinfo.h>
#include <sys/utsname.h>
#include <unistd.h>

#include <array>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <iostream>
#include <thread>

namespace {

bool ipv4_address(const std::string& address)
{
    in_addr parsed{};
    return inet_pton(AF_INET, address.c_str(), &parsed) == 1;
}

std::string device_specs()
{
    utsname host{};
    struct sysinfo memory{};
    uname(&host);
    sysinfo(&memory);
    const nlohmann::json specs = {
        {"hostname", host.nodename}, {"system", host.sysname},
        {"kernel", host.release}, {"architecture", host.machine},
        {"cpus", sysconf(_SC_NPROCESSORS_ONLN)},
        {"memoryBytes", static_cast<std::uint64_t>(memory.totalram) * memory.mem_unit}
    };
    return specs.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace);
}

struct Connection {
    std::unique_ptr<event_base, decltype(&event_base_free)> loop{event_base_new(), &event_base_free};
    std::unique_ptr<evdns_base, void (*)(evdns_base*)> dns{nullptr, [](evdns_base* value) {
        evdns_base_free(value, 0);
    }};
    TlsSocket socket{nullptr, &bufferevent_free};
    std::unique_ptr<event, decltype(&event_free)> timer{nullptr, &event_free};
    std::string checkin;
    bool registered = false;
    bool waiting_for_reply = false;

    void send_checkin()
    {
        waiting_for_reply = true;
        const auto frame = registered ? checkin + '\n' : checkin + ' ' + device_specs() + '\n';
        if (bufferevent_write(socket.get(), frame.data(), frame.size()) != 0)
            event_base_loopbreak(loop.get());
    }

    void run(SSL_CTX* context, const Config& config)
    {
        if (!loop)
            throw std::runtime_error("Could not create event loop.");
        const auto& server = config.get("server");
        const int port = parse_port(config.get("port"));
        if (!ipv4_address(server)) {
            dns.reset(evdns_base_new(loop.get(), 1));
            if (!dns)
                throw std::runtime_error("Could not initialize DNS.");
        }

        std::unique_ptr<SSL, decltype(&SSL_free)> ssl(SSL_new(context), &SSL_free);
        if (!ssl)
            throw std::runtime_error("Could not create TLS session.");
        const auto server_name = config.optional("server_name");
        const auto& identity = server_name.empty() ? server : server_name;
        if (ipv4_address(identity)) {
            if (X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(ssl.get()), identity.c_str()) != 1)
                throw std::runtime_error("Could not set the TLS IP identity.");
        } else if (X509_VERIFY_PARAM_set1_host(SSL_get0_param(ssl.get()), identity.c_str(), 0) != 1 ||
                   SSL_set_tlsext_host_name(ssl.get(), identity.c_str()) != 1) {
            throw std::runtime_error("Could not set the TLS server name.");
        }

        socket.reset(bufferevent_openssl_socket_new(loop.get(), -1, ssl.get(), BUFFEREVENT_SSL_CONNECTING,
                                                    BEV_OPT_CLOSE_ON_FREE | BEV_OPT_DEFER_CALLBACKS));
        if (!socket)
            throw std::runtime_error("Could not create TLS connection.");
        ssl.release();
        checkin = config.get("device_key");
        timer.reset(evtimer_new(loop.get(), [](evutil_socket_t, short, void* state) {
            static_cast<Connection*>(state)->send_checkin();
        }, this));
        if (!timer)
            throw std::runtime_error("Could not create check-in timer.");

        bufferevent_setcb(socket.get(), [](bufferevent* socket, void* state) {
            auto& self = *static_cast<Connection*>(state);
            std::array<char, device_reply.size()> response;
            if (bufferevent_read(socket, response.data(), response.size()) != response.size() ||
                !self.waiting_for_reply || std::string_view(response.data(), response.size()) != device_reply) {
                event_base_loopbreak(self.loop.get());
                return;
            }
            self.waiting_for_reply = false;
            if (!self.registered) {
                std::cout << "Device connected over TLS." << std::endl;
                self.registered = true;
            }
            const timeval interval{device_checkin_seconds, 0};
            if (evtimer_add(self.timer.get(), &interval) != 0)
                event_base_loopbreak(self.loop.get());
        }, nullptr, [](bufferevent* socket, short status, void* state) {
            auto& self = *static_cast<Connection*>(state);
            if (status == BEV_EVENT_CONNECTED) {
                const timeval checkin_timeout{device_checkin_seconds + 10, 0};
                bufferevent_set_timeouts(socket, &checkin_timeout, &checkin_timeout);
                self.send_checkin();
                return;
            }
            const long verification = SSL_get_verify_result(bufferevent_openssl_get_ssl(socket));
            if (verification != X509_V_OK)
                std::cerr << "TLS verification failed: " << X509_verify_cert_error_string(verification) << '\n';
            event_base_loopbreak(self.loop.get());
        }, this);
        const timeval handshake_timeout{10, 0};
        bufferevent_set_timeouts(socket.get(), &handshake_timeout, &handshake_timeout);
        bufferevent_setwatermark(socket.get(), EV_READ, device_reply.size(), device_reply.size());
        if (bufferevent_enable(socket.get(), EV_READ | EV_WRITE) != 0)
            throw std::runtime_error("Could not enable the TLS socket.");
        if (bufferevent_socket_connect_hostname(socket.get(), dns.get(), AF_INET,
                                                server.c_str(), port) == 0)
            event_base_dispatch(loop.get());
    }
};

} // namespace

int main(int argc, char** argv)
try {
    if (argc > 2) {
        std::cerr << "Usage: c2kitc [CONFIG_FILE]\n";
        return 2;
    }
    const Config config(argc == 2 ? argv[1] : "/etc/c2kitc.conf");
    std::signal(SIGPIPE, SIG_IGN);
    const auto context = tls_context(TLS_client_method());
    SSL_CTX_set_verify(context.get(), SSL_VERIFY_PEER, nullptr);
    const auto ca_file = config.resolve_path(config.optional("ca_file"));
    const int trust_loaded = ca_file.empty()
        ? SSL_CTX_set_default_verify_paths(context.get())
        : SSL_CTX_load_verify_locations(context.get(), ca_file.c_str(), nullptr);
    if (trust_loaded != 1)
        throw std::runtime_error("Could not load trusted certificates.");

    for (;;) {
        {
            Connection connection;
            connection.run(context.get(), config);
        }
        std::cerr << "c2kitc: Device connection ended. Retrying in 5 seconds.\n";
        std::this_thread::sleep_for(std::chrono::seconds(5));
    }
} catch (const std::exception& error) {
    std::cerr << "c2kitc: " << error.what() << '\n';
    return 1;
}
