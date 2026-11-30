#include "common.h"
#include "config.h"
#include "device_listener.h"

#include <event2/buffer.h>
#include <event2/event.h>
#include <event2/http.h>
#include <nlohmann/json.hpp>
#include <sodium.h>
#include <sqlite3.h>
#include <sys/stat.h>

#include <algorithm>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <ctime>
#include <fstream>
#include <iostream>
#include <memory>
#include <optional>
#include <sstream>

using Json = nlohmann::json;

namespace {

std::string random_token()
{
    unsigned char bytes[32];
    char hex[65];
    randombytes_buf(bytes, sizeof bytes);
    return sodium_bin2hex(hex, sizeof hex, bytes, sizeof bytes);
}

std::string token_hash(const std::string& token)
{
    unsigned char hash[crypto_hash_sha256_BYTES];
    char hex[2 * sizeof hash + 1];
    crypto_hash_sha256(hash, reinterpret_cast<const unsigned char*>(token.data()), token.size());
    return sodium_bin2hex(hex, sizeof hex, hash, sizeof hash);
}

std::string hash_password(const std::string& password)
{
    char result[crypto_pwhash_STRBYTES];
    if (crypto_pwhash_str(result, password.data(), password.size(), crypto_pwhash_OPSLIMIT_INTERACTIVE,
                          crypto_pwhash_MEMLIMIT_INTERACTIVE) != 0)
        throw std::runtime_error("Could not hash password.");
    return result;
}

bool valid_username(std::string_view username)
{
    return !username.empty() && username.size() <= 32 &&
           username.find_first_not_of("abcdefghijklmnopqrstuvwxyz0123456789._-") == std::string_view::npos;
}

bool valid_new_password(std::string_view password)
{
    // JSON strings are valid UTF-8. Each character starts with a non-continuation byte.
    return password.size() <= 128 && std::count_if(password.begin(), password.end(), [](unsigned char byte) {
        return (byte & 0xc0) != 0x80;
    }) >= 8;
}

std::string header(evhttp_request* request, const char* name)
{
    const char* value = evhttp_find_header(evhttp_request_get_input_headers(request), name);
    return value ? value : "";
}

void reply(evhttp_request* request, int status, const char* type, std::string_view content)
{
    auto* headers = evhttp_request_get_output_headers(request);
    evhttp_add_header(headers, "Content-Type", type);
    evhttp_add_header(headers, "Cache-Control", "no-store");
    evhttp_add_header(headers, "X-Content-Type-Options", "nosniff");
    evhttp_add_header(headers, "Referrer-Policy", "no-referrer");
    evhttp_add_header(headers, "Content-Security-Policy",
                      "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'");

    std::unique_ptr<evbuffer, decltype(&evbuffer_free)> buffer(evbuffer_new(), &evbuffer_free);
    if (!buffer || (!content.empty() && evbuffer_add(buffer.get(), content.data(), content.size()) != 0)) {
        evhttp_send_error(request, 500, nullptr);
        return;
    }
    evhttp_send_reply(request, status, nullptr, buffer.get());
}

void json_reply(evhttp_request* request, int status, const Json& data)
{
    reply(request, status, "application/json", data.dump());
}

void fail(evhttp_request* request, int status, std::string_view message)
{
    json_reply(request, status, {{"error", message}});
}

Json read_json(evhttp_request* request)
{
    if (header(request, "Content-Type") != "application/json")
        return {};
    auto* input = evhttp_request_get_input_buffer(request);
    std::string body(evbuffer_get_length(input), '\0');
    evbuffer_copyout(input, body.data(), body.size());
    auto value = Json::parse(body, nullptr, false);
    return value.is_object() ? std::move(value) : Json();
}

std::string field(const Json& data, const char* key)
{
    const auto value = data.find(key);
    return value == data.end() || !value->is_string() ? "" : value->get<std::string>();
}

class Statement {
    std::unique_ptr<sqlite3_stmt, decltype(&sqlite3_finalize)> statement_{nullptr, &sqlite3_finalize};

public:
    Statement(sqlite3* db, const char* sql)
    {
        sqlite3_stmt* stmt = nullptr;
        const int result = sqlite3_prepare_v2(db, sql, -1, &stmt, nullptr);
        statement_.reset(stmt);
        if (result != SQLITE_OK)
            throw std::runtime_error(sqlite3_errmsg(db));
    }

    void bind(int index, std::string_view value)
    {
        if (sqlite3_bind_text(statement_.get(), index, value.data(), value.size(), SQLITE_TRANSIENT) != SQLITE_OK)
            throw std::runtime_error("Could not bind SQLite text.");
    }

    void bind(int index, std::int64_t value)
    {
        if (sqlite3_bind_int64(statement_.get(), index, value) != SQLITE_OK)
            throw std::runtime_error("Could not bind SQLite integer.");
    }

    bool step()
    {
        const int result = sqlite3_step(statement_.get());
        if (result != SQLITE_ROW && result != SQLITE_DONE)
            throw std::runtime_error(sqlite3_errmsg(sqlite3_db_handle(statement_.get())));
        return result == SQLITE_ROW;
    }

    std::string text(int column) const
    {
        const auto* value = sqlite3_column_text(statement_.get(), column);
        return value ? reinterpret_cast<const char*>(value) : "";
    }

    std::int64_t number(int column) const { return sqlite3_column_int64(statement_.get(), column); }
};

struct RateLimit {
    int count = 0;
    std::chrono::steady_clock::time_point until{};

    bool allow(int limit)
    {
        const auto now = std::chrono::steady_clock::now();
        if (now >= until) {
            count = 0;
            until = now + std::chrono::minutes(1);
        }
        if (count >= limit)
            return false;
        ++count;
        return true;
    }
};

void execute_sql(sqlite3* db, const char* sql)
{
    if (sqlite3_exec(db, sql, nullptr, nullptr, nullptr) != SQLITE_OK)
        throw std::runtime_error(sqlite3_errmsg(db));
}

class Transaction {
    sqlite3* db_;

public:
    explicit Transaction(sqlite3* db) : db_(db) { execute_sql(db_, "BEGIN IMMEDIATE"); }
    Transaction(const Transaction&) = delete;
    Transaction& operator=(const Transaction&) = delete;

    ~Transaction()
    {
        if (db_)
            sqlite3_exec(db_, "ROLLBACK", nullptr, nullptr, nullptr);
    }

    void commit()
    {
        execute_sql(db_, "COMMIT");
        db_ = nullptr;
    }
};

struct App {
    const int port;
    const std::string origin;
    const bool https;
    const std::string web_root;
    std::unique_ptr<sqlite3, decltype(&sqlite3_close)> database{nullptr, &sqlite3_close};
    const std::string dummy_password = hash_password(random_token());
    RateLimit registrations, recoveries, logins;

    explicit App(const Config& config)
        : port(parse_port(config.get("web_port"))),
          origin(canonical_origin(config.get("web_origin"))),
          https(is_https(origin)),
          web_root(config.resolve_path(config.get("web_root")).string())
    {
        if (!std::ifstream(web_root + "/index.html"))
            throw std::runtime_error("Frontend not found at " + web_root);

        sqlite3* handle = nullptr;
        const int result = sqlite3_open(config.get("database").c_str(), &handle);
        database.reset(handle);
        if (result != SQLITE_OK)
            throw std::runtime_error(handle ? sqlite3_errmsg(handle) : "Could not open SQLite database.");

        execute_sql(db(), "PRAGMA foreign_keys = ON");
        if (Statement(db(), "SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'email'").step()) {
            Transaction migration(db());
            execute_sql(db(), R"SQL(
                ALTER TABLE accounts RENAME COLUMN email TO username;
                ALTER TABLE sessions RENAME COLUMN email TO username;
                ALTER TABLE accounts ADD COLUMN recovery_hash TEXT;
            )SQL");
            migration.commit();
        }
        Transaction migration(db());
        const bool old_devices = Statement(db(), "SELECT 1 FROM sqlite_master WHERE type='table' AND name='devices'").step()
            && !Statement(db(), "SELECT 1 FROM pragma_table_info('devices') WHERE name='name'").step();
        if (old_devices)
            execute_sql(db(), "ALTER TABLE devices RENAME TO old_devices");
        execute_sql(db(), R"SQL(
            CREATE TABLE IF NOT EXISTS accounts (
                username TEXT PRIMARY KEY,
                password TEXT NOT NULL,
                recovery_hash TEXT
            );
            CREATE TABLE IF NOT EXISTS sessions (
                token TEXT PRIMARY KEY,
                username TEXT NOT NULL REFERENCES accounts(username),
                expires INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS devices (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL DEFAULT '',
                username TEXT NOT NULL REFERENCES accounts(username),
                key_hash TEXT NOT NULL UNIQUE,
                last_seen INTEGER,
                connected_at INTEGER,
                address TEXT,
                specs TEXT
            );
        )SQL");
        if (old_devices) {
            execute_sql(db(), R"SQL(
                INSERT INTO devices (id, username, key_hash, last_seen, connected_at, address, specs)
                SELECT id, username, key_hash, last_seen, connected_at, address, specs FROM old_devices;
                DROP TABLE old_devices;
            )SQL");
        }
        execute_sql(db(), "CREATE INDEX IF NOT EXISTS devices_by_username ON devices(username)");
        if (Statement(db(), "SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'device_key'").step()) {
            execute_sql(db(), R"SQL(
                INSERT INTO devices (username, key_hash, last_seen)
                SELECT username, device_key, last_seen FROM accounts WHERE device_key IS NOT NULL;
                UPDATE accounts SET device_key = NULL, last_seen = NULL WHERE device_key IS NOT NULL;
            )SQL");
        }
        migration.commit();
    }

    sqlite3* db() const { return database.get(); }

    void register_user(evhttp_request* request, const Json& data)
    {
        const auto username = lower_ascii(field(data, "username"));
        const auto password = field(data, "password");
        if (!valid_username(username))
            return fail(request, 400, "Use 1 to 32 letters, numbers, dots, underscores, or hyphens for your username.");
        if (!valid_new_password(password))
            return fail(request, 400, "Use at least 8 characters and at most 128 bytes.");
        if (!registrations.allow(12))
            return fail(request, 429, "Too many signup requests. Try again in a minute.");

        Statement insert(db(), R"SQL(
            INSERT INTO accounts (username, password) VALUES (?1, ?2) ON CONFLICT(username) DO NOTHING
        )SQL");
        insert.bind(1, username);
        insert.bind(2, hash_password(password));
        insert.step();
        if (sqlite3_changes(db()) != 1)
            return fail(request, 409, "That username is already taken.");
        reply(request, 204, "application/json", {});
    }

    void recover(evhttp_request* request, const Json& data)
    {
        const auto username = lower_ascii(field(data, "username"));
        const auto key = lower_ascii(field(data, "recovery_key"));
        const auto password = field(data, "password");
        if (!valid_new_password(password))
            return fail(request, 400, "Use at least 8 characters and at most 128 bytes.");
        if (username.empty() || username.size() > 254 || !valid_token(key))
            return fail(request, 401, "Username or recovery key is incorrect.");
        if (!recoveries.allow(30))
            return fail(request, 429, "Too many recovery attempts. Try again in a minute.");

        const auto digest = token_hash(key);
        {
            Statement lookup(db(), "SELECT 1 FROM accounts WHERE username = ?1 AND recovery_hash = ?2");
            lookup.bind(1, username);
            lookup.bind(2, digest);
            if (!lookup.step())
                return fail(request, 401, "Username or recovery key is incorrect.");
        }

        const auto new_password = hash_password(password);
        const auto replacement = random_token();
        Transaction transaction(db());
        Statement update(db(), R"SQL(
            UPDATE accounts SET password = ?1, recovery_hash = ?2 WHERE username = ?3 AND recovery_hash = ?4
        )SQL");
        update.bind(1, new_password);
        update.bind(2, token_hash(replacement));
        update.bind(3, username);
        update.bind(4, digest);
        update.step();
        if (sqlite3_changes(db()) != 1)
            return fail(request, 401, "Username or recovery key is incorrect.");

        Statement revoke(db(), "DELETE FROM sessions WHERE username = ?1");
        revoke.bind(1, username);
        revoke.step();
        transaction.commit();
        set_cookie(request, "", 0);
        json_reply(request, 200, {{"recoveryKey", replacement}});
    }

    std::string session_token(evhttp_request* request) const
    {
        const auto cookies = header(request, "Cookie");
        std::string_view list(cookies);
        constexpr std::string_view name = "c2kit_session=";
        while (!list.empty()) {
            const auto delimiter = list.find(';');
            const auto part = list.substr(0, delimiter);
            const auto first = part.find_first_not_of(" \t");
            if (first != std::string_view::npos && part.substr(first, name.size()) == name)
                return std::string(part.substr(first + name.size()));
            if (delimiter == std::string_view::npos)
                break;
            list.remove_prefix(delimiter + 1);
        }
        return {};
    }

    void set_cookie(evhttp_request* request, const std::string& value, int age) const
    {
        const auto cookie = "c2kit_session=" + value + "; Path=/; HttpOnly; SameSite=Strict; Max-Age=" +
                            std::to_string(age) + (https ? "; Secure" : "");
        evhttp_add_header(evhttp_request_get_output_headers(request), "Set-Cookie", cookie.c_str());
    }

    void login(evhttp_request* request, const Json& data)
    {
        const auto username = lower_ascii(field(data, "username"));
        const auto password = field(data, "password");
        if (username.empty() || username.size() > 254 || password.empty() || password.size() > 128)
            return fail(request, 401, "Username or password is incorrect.");
        if (!logins.allow(30))
            return fail(request, 429, "Too many sign-in attempts. Try again in a minute.");

        Transaction transaction(db());
        Statement lookup(db(), "SELECT password, recovery_hash FROM accounts WHERE username = ?1 AND password IS NOT NULL");
        lookup.bind(1, username);
        const bool found = lookup.step();
        const auto hash = found ? lookup.text(0) : dummy_password;
        if (crypto_pwhash_str_verify(hash.c_str(), password.data(), password.size()) != 0 || !found)
            return fail(request, 401, "Username or password is incorrect.");

        constexpr int session_age = 8 * 60 * 60;
        const auto now = std::time(nullptr);
        const auto token = random_token();
        const bool replace_recovery_key = field(data, "replace_recovery_key") == "yes";
        std::string recovery_key;

        Statement cleanup(db(), "DELETE FROM sessions WHERE expires <= ?1 OR token = ?2");
        cleanup.bind(1, now);
        cleanup.bind(2, token_hash(session_token(request)));
        cleanup.step();
        Statement insert(db(), "INSERT INTO sessions (token, username, expires) VALUES (?1, ?2, ?3)");
        insert.bind(1, token_hash(token));
        insert.bind(2, username);
        insert.bind(3, now + session_age);
        insert.step();
        if (replace_recovery_key || lookup.text(1).empty()) {
            recovery_key = random_token();
            Statement update(db(), R"SQL(
                UPDATE accounts SET recovery_hash = ?1 WHERE username = ?2 AND (recovery_hash IS NULL OR ?3)
            )SQL");
            update.bind(1, token_hash(recovery_key));
            update.bind(2, username);
            update.bind(3, replace_recovery_key ? 1 : 0);
            update.step();
            if (sqlite3_changes(db()) != 1)
                recovery_key.clear();
        }
        transaction.commit();

        set_cookie(request, token, session_age);
        if (recovery_key.empty())
            return reply(request, 204, "application/json", {});
        json_reply(request, 200, {{"recoveryKey", recovery_key}});
    }

    std::optional<std::string> account(evhttp_request* request)
    {
        const auto token = session_token(request);
        if (!valid_token(token))
            return std::nullopt;
        Statement lookup(db(), "SELECT username FROM sessions WHERE token = ?1 AND expires > ?2");
        lookup.bind(1, token_hash(token));
        lookup.bind(2, std::time(nullptr));
        if (lookup.step())
            return lookup.text(0);
        return std::nullopt;
    }

    void logout(evhttp_request* request)
    {
        const auto token = session_token(request);
        if (valid_token(token)) {
            Statement erase(db(), "DELETE FROM sessions WHERE token = ?1");
            erase.bind(1, token_hash(token));
            erase.step();
        }
        set_cookie(request, "", 0);
        reply(request, 204, "application/json", {});
    }

    void device_status(evhttp_request* request, const std::string& username)
    {
        Statement lookup(db(), R"SQL(
            SELECT id, last_seen, connected_at, address, specs, name FROM devices WHERE username = ?1 ORDER BY id
        )SQL");
        lookup.bind(1, username);
        const auto cutoff = std::time(nullptr) - device_checkin_seconds * 3;
        auto devices = Json::array();
        while (lookup.step()) {
            const auto last_seen = lookup.number(1);
            auto specs = Json::parse(lookup.text(4), nullptr, false);
            devices.push_back({
                {"id", lookup.number(0)}, {"name", lookup.text(5)}, {"lastSeen", last_seen}, {"connectedAt", lookup.number(2)},
                {"address", lookup.text(3)}, {"online", last_seen > cutoff},
                {"specs", specs.is_object() ? std::move(specs) : Json::object()}
            });
        }
        json_reply(request, 200, {{"username", username}, {"devices", std::move(devices)}});
    }

    void device_key(evhttp_request* request, const std::string& username, const Json& data)
    {
        const auto token = random_token();
        std::int64_t id;
        if (const auto device = data.find("id"); device != data.end()) {
            if (!device->is_number_integer())
                return fail(request, 400, "Invalid device ID.");
            id = device->get<std::int64_t>();
            Statement update(db(), R"SQL(
                UPDATE devices SET key_hash = ?1, last_seen = NULL, connected_at = NULL, address = NULL
                WHERE username = ?2 AND id = ?3
            )SQL");
            update.bind(1, token_hash(token));
            update.bind(2, username);
            update.bind(3, id);
            update.step();
            if (sqlite3_changes(db()) != 1)
                return fail(request, 404, "Device not found.");
        } else {
            Statement insert(db(), "INSERT INTO devices (key_hash, username) VALUES (?1, ?2)");
            insert.bind(1, token_hash(token));
            insert.bind(2, username);
            insert.step();
            id = sqlite3_last_insert_rowid(db());
        }
        json_reply(request, 200, {{"id", id}, {"key", token}});
    }

    void edit_device(evhttp_request* request, const std::string& username, const Json& data, bool remove)
    {
        const auto id = data.find("id");
        if (id == data.end() || !id->is_number_integer())
            return fail(request, 400, "Invalid device ID.");

        Statement edit(db(), remove ? "DELETE FROM devices WHERE username = ?1 AND id = ?2"
                                    : "UPDATE devices SET name = ?3 WHERE username = ?1 AND id = ?2");
        edit.bind(1, username);
        edit.bind(2, id->get<std::int64_t>());
        if (!remove) {
            if (!data.contains("name") || !data["name"].is_string())
                return fail(request, 400, "A device name is required.");
            const auto name = field(data, "name");
            if (name.size() > 256 || name.find_first_of("\r\n") != std::string::npos || name.find('\0') != std::string::npos)
                return fail(request, 400, "Use a single-line name of up to 256 bytes.");
            edit.bind(3, name);
        }
        edit.step();
        if (sqlite3_changes(db()) != 1)
            return fail(request, 404, "Device not found.");
        reply(request, 204, "application/json", {});
    }

    bool device_checkin(const std::string& key, const std::string& address, bool first, std::string_view specs)
    {
        if (!specs.empty() && !Json::parse(specs, nullptr, false).is_object())
            return false;

        Statement update(db(), R"SQL(
            UPDATE devices SET last_seen = ?1, connected_at = CASE WHEN ?2 THEN ?1 ELSE connected_at END,
                address = ?3, specs = COALESCE(NULLIF(?4, ''), specs)
            WHERE key_hash = ?5
        )SQL");
        update.bind(1, std::time(nullptr));
        update.bind(2, first ? 1 : 0);
        update.bind(3, address);
        update.bind(4, specs);
        update.bind(5, token_hash(key));
        update.step();
        return sqlite3_changes(db()) == 1;
    }

    void asset(evhttp_request* request, const char* file, const char* type) const
    {
        std::ifstream input(web_root + "/" + file, std::ios::binary);
        if (!input)
            return fail(request, 404, "Frontend file not found.");
        std::ostringstream buffer;
        buffer << input.rdbuf();
        reply(request, 200, type, buffer.str());
    }

    void handle(evhttp_request* request)
    {
        const std::string_view path = evhttp_request_get_uri(request);
        const auto method = evhttp_request_get_command(request);
        if (method == EVHTTP_REQ_GET) {
            if (path == "/")
                return asset(request, "index.html", "text/html; charset=utf-8");
            if (path == "/app.css")
                return asset(request, "app.css", "text/css; charset=utf-8");
            if (path == "/app.js")
                return asset(request, "app.js", "text/javascript; charset=utf-8");
            if (path == "/img/c2kit.png")
                return asset(request, "img/c2kit.png", "image/png");
            if (path == "/api/device") {
                if (const auto username = account(request))
                    return device_status(request, *username);
                return fail(request, 401, "Sign in to view your devices.");
            }
        } else if (method == EVHTTP_REQ_POST) {
            if (header(request, "Origin") != origin)
                return fail(request, 403, "Request must come from the dashboard origin.");
            if (path == "/api/register")
                return register_user(request, read_json(request));
            if (path == "/api/recover")
                return recover(request, read_json(request));
            if (path == "/api/login")
                return login(request, read_json(request));
            if (path == "/api/logout")
                return logout(request);
            if (path == "/api/device/rename" || path == "/api/device/delete") {
                if (const auto username = account(request))
                    return edit_device(request, *username, read_json(request), path == "/api/device/delete");
                return fail(request, 401, "Sign in to manage your devices.");
            }
            if (path == "/api/device/key") {
                if (const auto username = account(request))
                    return device_key(request, *username, read_json(request));
                return fail(request, 401, "Sign in to create a device key.");
            }
        }
        fail(request, 404, "Page not found.");
    }
};

} // namespace

int main(int argc, char** argv)
try {
    if (argc > 2) {
        std::cerr << "Usage: c2kitd [CONFIG_FILE]\n";
        return 2;
    }

    umask(0077);
    std::signal(SIGPIPE, SIG_IGN);
    if (sodium_init() < 0)
        throw std::runtime_error("Could not initialize libsodium.");

    const Config config(argc == 2 ? argv[1] : "/etc/c2kitd.conf");
    App app(config);

    std::unique_ptr<event_base, decltype(&event_base_free)> loop(event_base_new(), &event_base_free);
    if (!loop)
        throw std::runtime_error("Could not create event loop.");

    std::unique_ptr<evhttp, decltype(&evhttp_free)> http(evhttp_new(loop.get()), &evhttp_free);
    if (!http)
        throw std::runtime_error("Could not create HTTP server.");

    // setup https server w/ tls creds
    evhttp_set_allowed_methods(http.get(), EVHTTP_REQ_GET | EVHTTP_REQ_POST);
    evhttp_set_max_headers_size(http.get(), 8192);
    evhttp_set_max_body_size(http.get(), 8192);
    evhttp_set_timeout(http.get(), 10);
    evhttp_set_gencb(http.get(), [](evhttp_request* request, void* state) {
        try {
            static_cast<App*>(state)->handle(request);
        } catch (const std::exception& error) {
            std::cerr << "Request failed: " << error.what() << '\n';
            fail(request, 500, "An internal error occurred.");
        }
    }, &app);

    if (evhttp_bind_socket(http.get(), "127.0.0.1", app.port) != 0)
        throw std::runtime_error("Could not listen on 127.0.0.1:" + std::to_string(app.port));

    std::unique_ptr<DeviceListener> devices;
    if (auto tls = DeviceListener::load_tls(config.resolve_path(config.optional("tls_cert")),
                                            config.resolve_path(config.optional("tls_key")))) {
        const auto& bind = config.get("device_bind");
        const auto port = parse_port(config.get("device_port"));
        devices = std::make_unique<DeviceListener>(loop.get(), bind, port, std::move(tls),
            [&app](const std::string& key, const std::string& address, bool first, std::string_view specs) {
                return app.device_checkin(key, address, first, specs);
            });
    } else {
        std::cout << "Device listener disabled. Set tls_cert and tls_key to enable it.\n";
    }

    std::cout << "Listening on 127.0.0.1:" << app.port << " | Dashboard: " << app.origin << std::endl;
    return event_base_dispatch(loop.get()) == 0 ? 0 : 1;
} catch (const std::exception& error) {
    std::cerr << "c2kitd: " << error.what() << '\n';
    return 1;
}
