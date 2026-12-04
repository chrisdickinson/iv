#pragma once
typedef struct DIR DIR;
struct dirent { unsigned long d_ino; unsigned char d_type; char d_name[256]; };
#define DT_DIR 4
#define DT_REG 8
DIR *opendir(const char *); struct dirent *readdir(DIR *); int closedir(DIR *);
