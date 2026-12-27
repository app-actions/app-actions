cmake_minimum_required(VERSION 3.21)
project(example-shrink LANGUAGES CXX)

include(GNUInstallDirs)
find_package(Qt6 6.5 REQUIRED COMPONENTS Concurrent DBus Widgets)
qt_standard_project_setup()
set(CMAKE_INCLUDE_CURRENT_DIR ON)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# The code that serves the interface comes from the published XML.
qt_add_dbus_adaptor(ADAPTOR
  ../../interfaces/io.github.app_actions.Provider1.xml
  shrink.h Shrink provideradaptor Provider1Adaptor)

qt_add_executable(example-shrink shrink.cpp shrink.h ${ADAPTOR})
qt_add_resources(example-shrink manifest PREFIX / FILES org.example.Shrink.json)
target_compile_options(example-shrink PRIVATE -Wall -Wextra)
target_link_libraries(example-shrink PRIVATE Qt6::Concurrent Qt6::DBus Qt6::Widgets)

set(bin ${CMAKE_INSTALL_FULL_BINDIR})
configure_file(org.example.Shrink.desktop org.example.Shrink.desktop @ONLY)
configure_file(org.example.Shrink.service org.example.Shrink.service @ONLY)
install(TARGETS example-shrink)
install(FILES org.example.Shrink.json DESTINATION ${CMAKE_INSTALL_DATADIR}/app-actions)
install(FILES ${CMAKE_CURRENT_BINARY_DIR}/org.example.Shrink.desktop
  DESTINATION ${CMAKE_INSTALL_DATADIR}/applications)
install(FILES ${CMAKE_CURRENT_BINARY_DIR}/org.example.Shrink.service
  DESTINATION ${CMAKE_INSTALL_DATADIR}/dbus-1/services)
