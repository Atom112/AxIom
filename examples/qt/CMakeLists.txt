cmake_minimum_required(VERSION 3.24)
project(AxIomQtExample LANGUAGES CXX)
# The installed axiom-qt static library is built with the release CRT; match it here.
set(CMAKE_BUILD_TYPE Release CACHE STRING "" FORCE)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)
# Allow the documented invocation from the repository root with a relative AxIom_DIR.
if(AxIom_DIR AND NOT IS_ABSOLUTE "${AxIom_DIR}")
  get_filename_component(_example_repo_root "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
  if(EXISTS "${_example_repo_root}/${AxIom_DIR}")
    set(AxIom_DIR "${_example_repo_root}/${AxIom_DIR}" CACHE PATH "" FORCE)
  endif()
endif()
find_package(AxIom CONFIG REQUIRED COMPONENTS Qt)
add_executable(axiom_qt_example main.cpp)
target_link_libraries(axiom_qt_example PRIVATE AxIom::qt Qt6::Core)
if(WIN32)
  add_custom_command(TARGET axiom_qt_example POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:AxIom::shared>"
            "$<TARGET_FILE_DIR:axiom_qt_example>/axiom.dll"
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:Qt6::Core>"
            "$<TARGET_FILE_DIR:axiom_qt_example>/Qt6Core.dll")
endif()
