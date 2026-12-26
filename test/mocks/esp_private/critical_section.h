/* Mock critical_section.h for host-side testing: one thread, no lock. */
#ifndef MOCK_CRITICAL_SECTION_H
#define MOCK_CRITICAL_SECTION_H
#define DEFINE_CRIT_SECTION_LOCK_STATIC(name) static int name
#define esp_os_enter_critical(lock) ((void)(lock))
#define esp_os_exit_critical(lock)  ((void)(lock))
#endif
