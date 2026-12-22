cmake_minimum_required(VERSION 3.24)
project(AxIomConsumer LANGUAGES C CXX)
# The prebuilt native static library uses the release CRT; match it in this consumer project.
set(CMAKE_BUILD_TYPE Release CACHE STRING "" FORCE)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_C_STANDARD 11)
# Allow the documented invocation from the repository root with a relative AxIom_DIR.
if(AxIom_DIR AND NOT IS_ABSOLUTE "${AxIom_DIR}")
  get_filename_component(_consumer_repo_root "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
  if(EXISTS "${_consumer_repo_root}/${AxIom_DIR}")
    set(AxIom_DIR "${_consumer_repo_root}/${AxIom_DIR}" CACHE PATH "" FORCE)
  endif()
endif()
find_package(AxIom CONFIG REQUIRED)
add_executable(consumer_shared consumer.cpp)
target_link_libraries(consumer_shared PRIVATE AxIom::cpp)
if(WIN32)
  add_custom_command(TARGET consumer_shared POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:AxIom::shared>"
            "$<TARGET_FILE_DIR:consumer_shared>/axiom.dll")
endif()
add_executable(consumer_static consumer.cpp)
target_link_libraries(consumer_static PRIVATE AxIom::cpp_static)
enable_testing()
add_test(NAME consumer_shared COMMAND consumer_shared)
add_test(NAME consumer_static COMMAND consumer_static)
