add_executable(qt_client_test qt_client_test.cpp)
target_link_libraries(qt_client_test PRIVATE axiom_qt Qt6::Core Threads::Threads)
add_dependencies(qt_client_test axiom_capi)
if(MSVC)
  target_compile_options(qt_client_test PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
endif()
if(WIN32)
  add_custom_command(TARGET qt_client_test POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "${AXIOM_STAGE_DIR}/bin/axiom.dll"
            "$<TARGET_FILE_DIR:qt_client_test>/axiom.dll")
endif()
if(WIN32)
  add_custom_command(TARGET qt_client_test POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:Qt6::Core>"
            "$<TARGET_FILE_DIR:qt_client_test>/Qt6Core.dll")
endif()
add_test(NAME qt_client_test COMMAND qt_client_test)
