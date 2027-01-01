module SvIntegerRanges (
    input logic clk,
    input logic [127:0] wide_in [5:2],
    output logic [127:0] wide_out [5:2],
    output logic [127:0] observed,
    input logic signed [64:0] signed_in [-2:1],
    output logic signed [64:0] signed_out [-2:1],
    output logic signed [64:0] observed_signed,
    input logic [4:7][7:0] ascending_in,
    output logic [4:7][7:0] ascending_out,
    input logic [-1:-4][7:0] negative_in,
    output logic [-1:-4][7:0] negative_out
);
    assign observed = wide_in[5];
    assign observed_signed = signed_in[-2];
    assign wide_out[5] = 128'h80000000000000000000000000000005;
    assign wide_out[4] = wide_in[4];
    assign wide_out[3] = wide_in[3];
    assign wide_out[2] = 128'h40000000000000000000000000000002;
    assign signed_out[-2] = -65'sd1;
    assign signed_out[-1] = signed_in[-1];
    assign signed_out[0] = signed_in[0];
    assign signed_out[1] = 65'h10000000000000000;
    assign ascending_out = ascending_in;
    assign negative_out = negative_in;
endmodule
