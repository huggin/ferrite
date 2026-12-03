#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <string.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/types.h>
struct P { uint64_t flags __attribute__((aligned(8))); uint32_t status; };
static int (*r_ioctl)(int, unsigned long, ...);
int ioctl(int fd, unsigned long req, ...) {
  if(!r_ioctl) r_ioctl=dlsym(RTLD_NEXT,"ioctl");
  va_list a; va_start(a,req); void*d=va_arg(a,void*); va_end(a);
  if(req==0x30000001){((struct P*)d)->status=0x56; return 0;}
  if(req==0x30000002) return 0;
  return r_ioctl(fd,req,d);
}
static int (*r_open)(const char*,int,...); static int (*r_open64)(const char*,int,...);
static int (*r_openat)(int,const char*,int,...);
#define FIX(p) (strcmp(p,"/dev/nvidia-uvm")==0 ? "/dev/null" : p)
int open(const char*p,int f,...){ if(!r_open) r_open=dlsym(RTLD_NEXT,"open"); va_list a; va_start(a,f); mode_t m=(f&O_CREAT)?va_arg(a,int):0; va_end(a); return r_open(FIX(p),f,m);}
int open64(const char*p,int f,...){ if(!r_open64) r_open64=dlsym(RTLD_NEXT,"open64"); va_list a; va_start(a,f); mode_t m=(f&O_CREAT)?va_arg(a,int):0; va_end(a); return r_open64(FIX(p),f,m);}
int openat(int d,const char*p,int f,...){ if(!r_openat) r_openat=dlsym(RTLD_NEXT,"openat"); va_list a; va_start(a,f); mode_t m=(f&O_CREAT)?va_arg(a,int):0; va_end(a); return r_openat(d,FIX(p),f,m);}
