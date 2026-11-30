cmake_minimum_required(VERSION 3.18)
project(c2kit LANGUAGES CXX)

find_package(PkgConfig REQUIRED)
find_package(nlohmann_json REQUIRED)
find_package(OpenSSL 3.0 REQUIRED)
pkg_check_modules(EVENT REQUIRED IMPORTED_TARGET libevent)
pkg_check_modules(EVENT_SSL REQUIRED IMPORTED_TARGET libevent_openssl)
pkg_check_modules(SODIUM REQUIRED IMPORTED_TARGET libsodium)
pkg_check_modules(SQLITE REQUIRED IMPORTED_TARGET sqlite3)

add_executable(c2kitd c2kitd/main.cpp c2kitd/device_listener.cpp)
target_link_libraries(c2kitd PRIVATE PkgConfig::EVENT PkgConfig::SODIUM
    PkgConfig::EVENT_SSL PkgConfig::SQLITE OpenSSL::SSL nlohmann_json::nlohmann_json)

add_executable(c2kitc c2kitc/main.cpp)
target_link_libraries(c2kitc PRIVATE PkgConfig::EVENT PkgConfig::EVENT_SSL OpenSSL::SSL nlohmann_json::nlohmann_json)

foreach(target c2kitd c2kitc)
    target_include_directories(${target} PRIVATE common)
    target_compile_features(${target} PRIVATE cxx_std_17)
    target_compile_options(${target} PRIVATE -Wall -Wextra -Wpedantic)
endforeach()
