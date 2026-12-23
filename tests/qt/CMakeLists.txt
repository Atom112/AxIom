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

add_executable(qt_action_test qt_action_test.cpp)
target_link_libraries(qt_action_test PRIVATE axiom_qt Qt6::Core Threads::Threads)
add_dependencies(qt_action_test axiom_capi)
if(MSVC)
  target_compile_options(qt_action_test PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
endif()
if(WIN32)
  add_custom_command(TARGET qt_action_test POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "${AXIOM_STAGE_DIR}/bin/axiom.dll"
            "$<TARGET_FILE_DIR:qt_action_test>/axiom.dll"
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:Qt6::Core>"
            "$<TARGET_FILE_DIR:qt_action_test>/Qt6Core.dll")
endif()
add_test(NAME qt_action_test COMMAND qt_action_test)

add_executable(qt_subagent_test qt_subagent_test.cpp)
target_link_libraries(qt_subagent_test PRIVATE axiom_qt Qt6::Core Threads::Threads)
add_dependencies(qt_subagent_test axiom_capi)
if(MSVC)
  target_compile_options(qt_subagent_test PRIVATE /W3 /D_CRT_SECURE_NO_WARNINGS)
endif()
if(WIN32)
  add_custom_command(TARGET qt_subagent_test POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "${AXIOM_STAGE_DIR}/bin/axiom.dll"
            "$<TARGET_FILE_DIR:qt_subagent_test>/axiom.dll"
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:Qt6::Core>"
            "$<TARGET_FILE_DIR:qt_subagent_test>/Qt6Core.dll")
endif()
add_test(NAME qt_subagent_test COMMAND qt_subagent_test)
