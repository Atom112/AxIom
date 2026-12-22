add_executable(cpp_parity parity.cpp)
target_link_libraries(cpp_parity PRIVATE AxIom::cpp axiom_test_cjson)
add_dependencies(cpp_parity axiom_capi)
if(MSVC)
  target_compile_options(cpp_parity PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
endif()
if(WIN32)
  add_custom_command(TARGET cpp_parity POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "${AXIOM_STAGE_DIR}/bin/axiom.dll"
            "$<TARGET_FILE_DIR:cpp_parity>/axiom.dll")
endif()
add_test(NAME cpp_parity
  COMMAND cpp_parity "${CMAKE_SOURCE_DIR}/tests/contracts" "${CMAKE_BINARY_DIR}/parity/cpp")

add_executable(cpp_raii raii_test.cpp)
target_link_libraries(cpp_raii PRIVATE AxIom::cpp)
add_dependencies(cpp_raii axiom_capi)
if(MSVC)
  target_compile_options(cpp_raii PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
endif()
if(WIN32)
  add_custom_command(TARGET cpp_raii POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "${AXIOM_STAGE_DIR}/bin/axiom.dll"
            "$<TARGET_FILE_DIR:cpp_raii>/axiom.dll")
endif()
add_test(NAME cpp_raii COMMAND cpp_raii)
