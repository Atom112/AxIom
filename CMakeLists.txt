cmake_minimum_required(VERSION 3.24)

# Single version source: [workspace.package].version in the root Cargo.toml.
file(READ "${CMAKE_SOURCE_DIR}/Cargo.toml" AXIOM_CARGO_TOML)
string(REGEX MATCH "version = \"([0-9]+\\.[0-9]+\\.[0-9]+)\"" AXIOM_VERSION_MATCH "${AXIOM_CARGO_TOML}")
if(NOT AXIOM_VERSION_MATCH)
  message(FATAL_ERROR "Could not determine AxIom version from Cargo.toml")
endif()
set(AXIOM_VERSION "${CMAKE_MATCH_1}")

project(AxIom VERSION ${AXIOM_VERSION} LANGUAGES C CXX)

option(AXIOM_BUILD_QT "Build the Qt6 Core adapter" OFF)
option(AXIOM_BUILD_TESTS "Build AxIom tests" ON)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if(AXIOM_BUILD_QT)
  set(CMAKE_AUTOMOC ON)
endif()

set(AXIOM_CARGO_TARGET_DIR "${CMAKE_BINARY_DIR}/cargo-target" CACHE PATH "Cargo target directory for CMake builds")
set(AXIOM_STAGE_DIR "${CMAKE_BINARY_DIR}/stage")
if(APPLE)
  set(CMAKE_BUILD_RPATH "${AXIOM_STAGE_DIR}/lib")
endif()
find_program(CARGO_EXECUTABLE cargo REQUIRED)

# Determine the native libraries required when linking the static library.
execute_process(
  COMMAND "${CMAKE_COMMAND}" -E env
          "CARGO_TERM_COLOR=never"
          "CARGO_TARGET_DIR=${AXIOM_CARGO_TARGET_DIR}"
          "${CARGO_EXECUTABLE}" rustc --release -p axiom-agent-capi
          --manifest-path "${CMAKE_SOURCE_DIR}/Cargo.toml"
          -- --print native-static-libs
  WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}"
  RESULT_VARIABLE AXIOM_NATIVE_RESULT
  OUTPUT_VARIABLE AXIOM_NATIVE_OUT
  ERROR_VARIABLE AXIOM_NATIVE_ERR
)
if(NOT AXIOM_NATIVE_RESULT EQUAL 0)
  message(FATAL_ERROR "Failed to query native static libraries:\n${AXIOM_NATIVE_ERR}")
endif()
string(REGEX MATCH "native-static-libs: [^\r\n]*" AXIOM_NATIVE_LINE "${AXIOM_NATIVE_OUT}\n${AXIOM_NATIVE_ERR}")
if(NOT AXIOM_NATIVE_LINE)
  message(FATAL_ERROR "native-static-libs not reported by cargo")
endif()
string(ASCII 27 AXIOM_ESC)
string(REGEX REPLACE "${AXIOM_ESC}\\[[0-9;]*[A-Za-z]" "" AXIOM_NATIVE_LINE "${AXIOM_NATIVE_LINE}")
string(REPLACE "native-static-libs:" "" AXIOM_NATIVE_STATIC_LIBS "${AXIOM_NATIVE_LINE}")
string(STRIP "${AXIOM_NATIVE_STATIC_LIBS}" AXIOM_NATIVE_STATIC_LIBS)
message(STATUS "AxIom ${AXIOM_VERSION} native static libs: ${AXIOM_NATIVE_STATIC_LIBS}")
separate_arguments(AXIOM_NATIVE_STATIC_LIBS_RAW NATIVE_COMMAND "${AXIOM_NATIVE_STATIC_LIBS}")
list(REMOVE_ITEM AXIOM_NATIVE_STATIC_LIBS_RAW "-lc")
set(AXIOM_NATIVE_STATIC_LIBS_LIST "")
set(AXIOM_NATIVE_NEXT_IS_FRAMEWORK FALSE)
foreach(item IN LISTS AXIOM_NATIVE_STATIC_LIBS_RAW)
  if(AXIOM_NATIVE_NEXT_IS_FRAMEWORK)
    list(APPEND AXIOM_NATIVE_STATIC_LIBS_LIST "-framework ${item}")
    set(AXIOM_NATIVE_NEXT_IS_FRAMEWORK FALSE)
  elseif(item STREQUAL "-framework")
    set(AXIOM_NATIVE_NEXT_IS_FRAMEWORK TRUE)
  elseif(NOT item STREQUAL "-lc")
    if(item MATCHES "^/")
      list(APPEND AXIOM_NATIVE_STATIC_LIBS_LIST "LINKER:${item}")
    else()
      list(APPEND AXIOM_NATIVE_STATIC_LIBS_LIST "${item}")
    endif()
  endif()
endforeach()
message(STATUS "AxIom ${AXIOM_VERSION} native static link items: ${AXIOM_NATIVE_STATIC_LIBS_LIST}")

file(GLOB_RECURSE AXIOM_RUST_SOURCES CONFIGURE_DEPENDS
  "${CMAKE_SOURCE_DIR}/crates/*.rs"
  "${CMAKE_SOURCE_DIR}/crates/*/Cargo.toml")

set(AXIOM_STAGED_MARKER "${AXIOM_STAGE_DIR}/.staged")
if(WIN32)
  set(AXIOM_STAGED_FILES "${AXIOM_STAGE_DIR}/bin/axiom.dll" "${AXIOM_STAGE_DIR}/lib/axiom.lib" "${AXIOM_STAGE_DIR}/lib/axiom_static.lib")
elseif(APPLE)
  set(AXIOM_STAGED_FILES "${AXIOM_STAGE_DIR}/lib/libaxiom.dylib" "${AXIOM_STAGE_DIR}/lib/libaxiom.a")
else()
  set(AXIOM_STAGED_FILES "${AXIOM_STAGE_DIR}/lib/libaxiom.so.1" "${AXIOM_STAGE_DIR}/lib/libaxiom.so" "${AXIOM_STAGE_DIR}/lib/libaxiom.so.${AXIOM_VERSION}" "${AXIOM_STAGE_DIR}/lib/libaxiom.a")
endif()
add_custom_command(
  OUTPUT "${AXIOM_STAGED_MARKER}"
  COMMAND "${CMAKE_COMMAND}" -E env "CARGO_TARGET_DIR=${AXIOM_CARGO_TARGET_DIR}"
          "${CARGO_EXECUTABLE}" build --release -p axiom-agent-capi
          --manifest-path "${CMAKE_SOURCE_DIR}/Cargo.toml"
  COMMAND "${CMAKE_COMMAND}"
          "-DTARGET_DIR=${AXIOM_CARGO_TARGET_DIR}"
          "-DSTAGE_DIR=${AXIOM_STAGE_DIR}"
          "-DVERSION=${AXIOM_VERSION}"
          "-DSYSTEM_NAME=${CMAKE_SYSTEM_NAME}"
          -P "${CMAKE_SOURCE_DIR}/cmake/stage_capi.cmake"
  COMMAND "${CMAKE_COMMAND}" -E touch "${AXIOM_STAGED_MARKER}"
  BYPRODUCTS ${AXIOM_STAGED_FILES}
  DEPENDS ${AXIOM_RUST_SOURCES}
  WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}"
  COMMENT "Building and staging AxIom native C ABI libraries"
  VERBATIM)
add_custom_target(axiom_capi ALL DEPENDS "${AXIOM_STAGED_MARKER}")

add_library(AxIom::shared SHARED IMPORTED GLOBAL)
set_target_properties(AxIom::shared PROPERTIES
  INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_SOURCE_DIR}/include")
add_library(AxIom::static STATIC IMPORTED GLOBAL)
set_target_properties(AxIom::static PROPERTIES
  INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_SOURCE_DIR}/include"
  INTERFACE_LINK_LIBRARIES "${AXIOM_NATIVE_STATIC_LIBS_LIST}")
if(WIN32)
  set_target_properties(AxIom::shared PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/bin/axiom.dll"
    IMPORTED_IMPLIB "${AXIOM_STAGE_DIR}/lib/axiom.lib")
  set_target_properties(AxIom::static PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/lib/axiom_static.lib")
elseif(APPLE)
  set_target_properties(AxIom::shared PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/lib/libaxiom.dylib")
  set_target_properties(AxIom::static PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/lib/libaxiom.a")
else()
  set_target_properties(AxIom::shared PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/lib/libaxiom.so.1"
    IMPORTED_SONAME "libaxiom.so.1")
  set_target_properties(AxIom::static PROPERTIES
    IMPORTED_LOCATION "${AXIOM_STAGE_DIR}/lib/libaxiom.a")
endif()

# C++ header-only RAII wrapper (AxIom::cpp / AxIom::cpp_static).
add_library(AxIom::cpp INTERFACE IMPORTED GLOBAL)
set_target_properties(AxIom::cpp PROPERTIES
  INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_SOURCE_DIR}/include"
  INTERFACE_LINK_LIBRARIES "AxIom::shared")
add_library(AxIom::cpp_static INTERFACE IMPORTED GLOBAL)
set_target_properties(AxIom::cpp_static PROPERTIES
  INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_SOURCE_DIR}/include"
  INTERFACE_LINK_LIBRARIES "AxIom::static")

if(AXIOM_BUILD_QT)
  find_package(Qt6 REQUIRED COMPONENTS Core)
  add_library(axiom_qt STATIC
    bindings/axiom-qt/AxiomClient.cpp
    bindings/axiom-qt/AxiomClient.h)
  set_target_properties(axiom_qt PROPERTIES
    OUTPUT_NAME "axiom-qt"
    POSITION_INDEPENDENT_CODE ON)
  target_include_directories(axiom_qt PUBLIC
    "${CMAKE_SOURCE_DIR}/include"
    "${CMAKE_SOURCE_DIR}/bindings/axiom-qt")
  target_link_libraries(axiom_qt PUBLIC AxIom::cpp Qt6::Core)
  add_library(AxIom::qt ALIAS axiom_qt)
endif()

if(AXIOM_BUILD_TESTS)
  enable_testing()
  find_package(Threads REQUIRED)
  # Test-only cJSON: prefer a locally installed package (package config or headers+library);
  # fall back to the vendored source tree for offline builds.
  find_package(cJSON CONFIG QUIET)
  if(TARGET cJSON::cJSON)
    add_library(axiom_test_cjson INTERFACE)
    target_link_libraries(axiom_test_cjson INTERFACE cJSON::cJSON)
  else()
    find_path(AXIOM_CJSON_INCLUDE_DIR NAMES cJSON.h)
    find_library(AXIOM_CJSON_LIBRARY NAMES cjson cJSON)
    if(AXIOM_CJSON_INCLUDE_DIR AND AXIOM_CJSON_LIBRARY)
      add_library(axiom_test_cjson INTERFACE)
      target_include_directories(axiom_test_cjson INTERFACE "${AXIOM_CJSON_INCLUDE_DIR}")
      target_link_libraries(axiom_test_cjson INTERFACE "${AXIOM_CJSON_LIBRARY}")
    else()
      add_library(axiom_test_cjson STATIC tests/c/third_party/cJSON/cJSON.c)
      set_target_properties(axiom_test_cjson PROPERTIES POSITION_INDEPENDENT_CODE ON)
      target_include_directories(axiom_test_cjson PUBLIC tests/c/third_party/cJSON)
    endif()
  endif()

  foreach(kind shared static)
    if(kind STREQUAL "shared")
      add_executable(c_shared tests/c/smoke.c)
      target_link_libraries(c_shared PRIVATE AxIom::shared axiom_test_cjson Threads::Threads)
      if(WIN32)
        add_custom_command(TARGET c_shared POST_BUILD
          COMMAND "${CMAKE_COMMAND}" -E copy_if_different
                  "${AXIOM_STAGE_DIR}/bin/axiom.dll"
                  "$<TARGET_FILE_DIR:c_shared>/axiom.dll")
      endif()
      add_dependencies(c_shared axiom_capi)
      if(MSVC)
        target_compile_options(c_shared PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
      endif()
      add_test(NAME c_shared COMMAND c_shared)
    else()
      add_executable(c_static tests/c/smoke.c)
      target_compile_definitions(c_static PRIVATE AXIOM_STATIC)
      target_link_libraries(c_static PRIVATE AxIom::static axiom_test_cjson Threads::Threads)
      add_dependencies(c_static axiom_capi)
      if(MSVC)
        target_compile_options(c_static PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
      endif()
      add_test(NAME c_static COMMAND c_static)
    endif()
  endforeach()

  if(EXISTS "${CMAKE_SOURCE_DIR}/tests/cpp/CMakeLists.txt")
    add_subdirectory(tests/cpp)
  endif()
  if(AXIOM_BUILD_QT AND EXISTS "${CMAKE_SOURCE_DIR}/tests/qt/CMakeLists.txt")
    add_subdirectory(tests/qt)
  endif()
endif()

# Install rules and CMake package config.
include(GNUInstallDirs)
include(CMakePackageConfigHelpers)
install(DIRECTORY include/axiom/ DESTINATION include/axiom)
if(WIN32)
  install(FILES "${AXIOM_STAGE_DIR}/bin/axiom.dll" DESTINATION bin)
  install(FILES "${AXIOM_STAGE_DIR}/lib/axiom.lib" "${AXIOM_STAGE_DIR}/lib/axiom_static.lib" DESTINATION lib)
elseif(APPLE)
  install(FILES "${AXIOM_STAGE_DIR}/lib/libaxiom.dylib" "${AXIOM_STAGE_DIR}/lib/libaxiom.a" DESTINATION lib)
else()
  install(FILES "${AXIOM_STAGE_DIR}/lib/libaxiom.so.${AXIOM_VERSION}" "${AXIOM_STAGE_DIR}/lib/libaxiom.a" DESTINATION lib)
  install(CODE "
    execute_process(COMMAND \"${CMAKE_COMMAND}\" -E create_symlink
      \"libaxiom.so.${AXIOM_VERSION}\" \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/lib/libaxiom.so.1\")
    execute_process(COMMAND \"${CMAKE_COMMAND}\" -E create_symlink
      \"libaxiom.so.1\" \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/lib/libaxiom.so\")
  ")
endif()
if(AXIOM_BUILD_QT)
  install(TARGETS axiom_qt ARCHIVE DESTINATION lib)
  install(FILES
    bindings/axiom-qt/AxiomClient.h
    bindings/axiom-qt/AxiomClient.cpp
    DESTINATION include/axiom)
endif()
set(AXIOM_CMAKE_INSTALL_DIR "lib/cmake/AxIom")
configure_package_config_file(
  "${CMAKE_SOURCE_DIR}/cmake/AxIomConfig.cmake.in"
  "${CMAKE_BINARY_DIR}/AxIomConfig.cmake"
  INSTALL_DESTINATION "${AXIOM_CMAKE_INSTALL_DIR}")
write_basic_package_version_file(
  "${CMAKE_BINARY_DIR}/AxIomConfigVersion.cmake"
  VERSION "${AXIOM_VERSION}"
  COMPATIBILITY SameMajorVersion)
install(FILES
  "${CMAKE_BINARY_DIR}/AxIomConfig.cmake"
  "${CMAKE_BINARY_DIR}/AxIomConfigVersion.cmake"
  DESTINATION "${AXIOM_CMAKE_INSTALL_DIR}")
